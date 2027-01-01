#!/usr/bin/env bash
set -euo pipefail
arch=$(dpkg --print-architecture)
case "$arch" in
    arm64)
        storage=c2da0e5e9857b4f61b6342bb56bcab009b41b13f3221860eb8b8f2a056a05911
        sha=ba12baea595db14c6aa9e344a42bfedeca4de07d9582df2fb80a89c88916516f ;;
    amd64)
        storage=58728c23a41245fbea73c5b1376246544219c0b8fc3cd2ebde239cb1fde2c5b2
        sha=5b3ed2510ffa86a4234d930dacb2a483bdafb0c931a46ca2f0e5c29237d311c0 ;;
    *) exit 2 ;;
esac
tools=$(mktemp -d)
trap 'rm -rf "$tools"' EXIT
curl -fsSL --retry 3 "https://github.com/Containerpak/cpak/releases/download/v2.14.29/cpak-linux-$arch" -o "$tools/cpak"
echo "$sha  $tools/cpak" | sha256sum -c -
curl -fsSL --retry 3 "https://github.com/Containerpak/cpak/releases/download/v2.14.29/cpak-storaged-linux-$arch" -o "$tools/cpak-storaged"
echo "$storage  $tools/cpak-storaged" | sha256sum -c -
chmod 755 "$tools/cpak" "$tools/cpak-storaged"
export PATH="$tools:$PATH"
# Install Cpak's executable-specific profile only on disposable hosted VMs.
# Keep Ubuntu's user namespace restriction in place for all other programs.
if [[ ${GITHUB_ACTIONS:-} == true && ${CPAK_RUNNER_ENVIRONMENT:-} == github-hosted ]] &&
    grep -qx 1 /proc/sys/kernel/apparmor_restrict_unprivileged_userns; then
    cpak system setup
fi
bash packaging/cpak/build.sh "$arch"
tar xf dist/goshview-*-"$arch"-cpak.tar -C "$tools"
python3 "$tools"/goshview-*-"$arch"-cpak/local.py test
