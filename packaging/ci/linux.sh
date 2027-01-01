#!/usr/bin/env bash
set -euo pipefail
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
[[ $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
cpu=$(uname -m)
case "$cpu" in
    aarch64) deb=arm64; machine=AArch64 ;;
    x86_64) deb=amd64; machine=X86-64 ;;
    *) exit 1 ;;
esac
out=$PWD/dist
prefix=goshview-$version-linux
id=io.github.goshitsarch_eng.goshview
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
root=$work/root
mkdir -p "$out" "$root/usr/bin"
for program in goshview goshview-host; do
    src=target/release/$program
    readelf -h "$src" | grep -i "Machine:.*$machine"
    ldd "$src" >"$work/libs"
    if grep 'not found' "$work/libs"; then exit 1; fi
    install -Dm755 "$src" "$root/usr/lib/goshview/$program"
    ln -s "../lib/goshview/$program" "$root/usr/bin/$program"
    "$root/usr/bin/$program" --version | grep -F "$version"
done
install -Dm644 packaging/linux/goshview.desktop "$root/usr/share/applications/$id.desktop"
install -Dm644 packaging/icon/goshview.svg "$root/usr/share/icons/hicolor/scalable/apps/goshview.svg"
tar -C "$root/usr/lib" -czf "$out/$prefix-$cpu.tar.gz" goshview
# Flatpak validates exported icons even on runners without the SVG loader.
install -Dm644 packaging/icon/png/256.png "$work/flat/files/share/icons/hicolor/256x256/apps/$id.png"
cd "$work"
mkdir -p debian root/DEBIAN
touch debian/control
deps=$(dpkg-shlibdeps --ignore-missing-info -O root/usr/lib/goshview/goshview{,-host} | sed -n 's/^shlibs:Depends=//p')
test -n "$deps"
cat >root/DEBIAN/control <<DEB
Package: goshview
Version: $version-1
Architecture: $deb
Maintainer: Goshview maintainers <goshitsarch-eng@users.noreply.github.com>
Description: Remote desktop viewer and host
Depends: $deps
Recommends: libvulkan1, xdg-desktop-portal, libopenh264-7, libx264-164
DEB
dpkg-deb --root-owner-group --build root "$out/$prefix-$deb.deb"
dpkg-deb -x "$out/$prefix-$deb.deb" unpacked
diff -r root/usr unpacked/usr
cat >goshview.spec <<RPM
Name: goshview
Version: $version
Release: 1
Summary: Remote desktop viewer and host
License: AGPL-3.0-only
%description
Remote desktop viewer and host.
%install
mkdir -p %{buildroot}
cp -a $root/usr %{buildroot}/
%files
/usr/bin/goshview
/usr/bin/goshview-host
/usr/lib/goshview
/usr/share/applications/$id.desktop
/usr/share/icons/hicolor/scalable/apps/goshview.svg
RPM
rpmbuild -bb --define "_topdir $work/rpm" --define '_build_id_links none' --define '__os_install_post %{nil}' goshview.spec
rpmfile=$out/$prefix-$cpu.rpm
cp "rpm/RPMS/$cpu/goshview-$version-1.$cpu.rpm" "$rpmfile"
rpm -K "$rpmfile"
test "$(rpm -qp --qf '%{ARCH}' "$rpmfile")" = "$cpu"
mkdir -p flat/files/bin
cp -a root/usr/lib/goshview/. flat/files/bin/
cp -a root/usr/share/applications flat/files/share/
sed -i "s/^Icon=goshview$/Icon=$id/" "flat/files/share/applications/$id.desktop"
cat >flat/metadata <<META
[Application]
name=$id
runtime=org.freedesktop.Platform/$cpu/25.08
sdk=org.freedesktop.Sdk/$cpu/25.08
command=goshview
META
flatpak build-finish --share=ipc --share=network --socket=wayland --socket=fallback-x11 --socket=pulseaudio --device=dri flat
flatpak build-export --arch="$cpu" repo flat stable
flatpak build-bundle --arch="$cpu" repo "$out/$prefix-$cpu.flatpak" "$id" stable
ostree init --mode=archive-z2 --repo=verify
flatpak build-import-bundle verify "$out/$prefix-$cpu.flatpak"
ostree --repo=verify checkout --user-mode "app/$id/$cpu/stable" flatcheck
diff -r flat/files/bin flatcheck/files/bin
