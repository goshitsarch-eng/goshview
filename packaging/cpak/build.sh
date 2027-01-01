#!/usr/bin/env bash
# Build a self-contained Cpak development bundle without pushing an image.
set -euo pipefail
arch=${1:-$(dpkg --print-architecture)}
bin=${2:-target/release}
case "$arch" in
    arm64) machine=AArch64; digest=90aa95dc2dc1c90f4757324b71c82f19bcafc69e46b22ac44fa3aeef7541a563 ;;
    amd64) machine=X86-64; digest=2cdbdced2e493da98397988c0b9d4da21e8d4e4294a9bda51ee17d2df95e246a ;;
    *) exit 2 ;;
esac
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
name=goshview-$version-linux-$arch-cpak
mkdir -p dist
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/layer
bundle=$work/$name
mkdir -p "$root" "$bundle"
if [[ -n ${CPAK_RUNTIME:-} ]]; then
    cp -a "$CPAK_RUNTIME/." "$root/"
else
    bash packaging/cpak/runtime.sh "$arch" "$root"
fi
for exe in goshview goshview-host; do
    readelf -h "$bin/$exe" | grep -i "Machine:.*$machine"
    install -Dm755 "$bin/$exe" "$root/usr/bin/$exe"
done
install -Dm644 packaging/linux/goshview.desktop "$root/usr/share/applications/goshview.desktop"
install -Dm644 packaging/icon/png/256.png "$root/usr/share/icons/hicolor/256x256/apps/goshview.png"
cat >"$work/Containerfile" <<DOCKER
FROM docker.io/library/ubuntu@sha256:$digest
COPY layer/ /
ENTRYPOINT ["/usr/bin/goshview"]
DOCKER
tag=localhost/goshview-cpak:$version-$arch
podman build --pull=missing --arch "$arch" -t "$tag" "$work"
podman save --format oci-dir -o "$bundle/image" "$tag"
cp packaging/cpak/{local.py,README.md} "$bundle/"
python3 "$bundle/local.py" prepare "$arch" "$version"
cpak validate "$bundle/cpak.json"
tar -C "$work" -cf "dist/$name.tar" "$name"
