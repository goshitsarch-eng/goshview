#!/usr/bin/env bash
set -euo pipefail
arch=$(dpkg --print-architecture)
if [[ ${1:-} == build ]]; then
    bash packaging/cpak/build.sh "$arch"
    unpack=$(mktemp -d)
    trap 'rm -rf "$unpack"' EXIT
    tar xf dist/goshview-*-"$arch"-cpak.tar -C "$unpack"
    python3 "$unpack"/goshview-*-"$arch"-cpak/local.py test
    exit
fi
[[ $# == 0 ]] || [[ ${1:-} == setup && ${GITHUB_ACTIONS:-} == true && ${CPAK_RUNNER_ENVIRONMENT:-} == github-hosted ]] || exit 2
case "$arch" in
    arm64)
        storage=c2da0e5e9857b4f61b6342bb56bcab009b41b13f3221860eb8b8f2a056a05911
        sha=ba12baea595db14c6aa9e344a42bfedeca4de07d9582df2fb80a89c88916516f ;;
    amd64)
        storage=58728c23a41245fbea73c5b1376246544219c0b8fc3cd2ebde239cb1fde2c5b2
        sha=5b3ed2510ffa86a4234d930dacb2a483bdafb0c931a46ca2f0e5c29237d311c0 ;;
    *) exit 2 ;;
esac
tools=$(mktemp -d "${RUNNER_TEMP:-/tmp}/cpak.XXXXXXXX")
if [[ $# == 0 ]]; then trap 'rm -rf "$tools"' EXIT; fi
curl -fsSL --retry 3 "https://github.com/Containerpak/cpak/releases/download/v2.14.29/cpak-linux-$arch" -o "$tools/cpak"
echo "$sha  $tools/cpak" | sha256sum -c -
curl -fsSL --retry 3 "https://github.com/Containerpak/cpak/releases/download/v2.14.29/cpak-storaged-linux-$arch" -o "$tools/cpak-storaged"
echo "$storage  $tools/cpak-storaged" | sha256sum -c -
chmod 755 "$tools/cpak" "$tools/cpak-storaged"
export PATH="$tools:$PATH"
if [[ $# == 0 ]]; then
    bash "$0" build
    exit
fi
# Install Cpak's executable-specific profile only on disposable hosted VMs.
# Keep Ubuntu's user namespace restriction in place for all other programs.
if grep -qx 1 /proc/sys/kernel/apparmor_restrict_unprivileged_userns; then
    # Hosted Ubuntu allows group writes under /usr/local. Cpak requires
    # trusted binary, D-Bus activation and session directories.
    for dir in /usr/local/{bin,share/dbus-1/system-services,share/wayland-sessions} \
        /etc/dbus-1/system.d /usr/share/polkit-1/actions; do
        test ! -L "$dir"
        sudo mkdir -p "$dir"
        stat -c '%n %u %a' "$dir"
        sudo chown root "$dir"
        sudo chmod go-w "$dir"
        stat -c '%n %u %a' "$dir"
    done
    cpak system setup
fi
echo "$tools" >> "$GITHUB_PATH"
