#!/usr/bin/env bash
# Run locally from a trusted checkout. The private key stays on this computer.
set -euo pipefail
umask 077
repo=goshitsarch-eng/goshview
out=${1:?Provide a new output directory}
mkdir "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cd "$work"
private_key=$(openssl req -x509 -newkey rsa:3072 -nodes -days 1 -subj /CN=Goshview-Delivery \
    -keyout /dev/stdout -out recipient.pem 2>/dev/null)
cert=$(openssl base64 -A -in recipient.pem)
# Use the run returned by the dispatch, never another maintainer's latest run.
run=$(gh api "repos/$repo/actions/workflows/desktop.yml/dispatches" \
    -f ref=main -f "inputs[delivery_certificate]=$cert" -F return_run_details=true --jq .workflow_run_id)
[[ $run =~ ^[0-9]+$ ]]
echo "https://github.com/$repo/actions/runs/$run"
for attempt in {1..260}; do
    state=$(gh api "repos/$repo/actions/runs/$run" --jq .status) || state=retry
    if [[ $state == completed ]]; then break; fi
    sleep 30
done
[[ $state == completed ]]
for retry in 1 2 3; do
    if gh run download "$run" -R "$repo" -D "download-$retry" -p "goshview-*"; then
        mv "download-$retry" downloads
        break
    fi
    sleep 5
done
for runner in windows-2025 windows-11-arm ubuntu-24.04 ubuntu-24.04-arm; do
    file="downloads/goshview-$runner/packages.cms"
    [[ -f $file ]] || continue
    openssl cms -decrypt -binary -inform DER -in "$file" -inkey /dev/stdin -out packages.tar < <(printf '%s\n' "$private_key")
    mkdir "$runner"
    python3 - "$runner" <<'PY'
import re, sys, tarfile
with tarfile.open("packages.tar") as archive:
    for member in archive:
        if not member.isfile() or not re.fullmatch(r"SHA256SUMS|goshview-[a-zA-Z0-9._-]+", member.name):
            raise ValueError("Unexpected package entry")
        archive.extract(member, sys.argv[1], filter="data")
PY
    (cd "$runner" && sha256sum --check --strict SHA256SUMS)
    mv "$runner" "$out/"
    echo "Delivered $runner"
done
unset private_key
for runner in windows-2025 windows-11-arm ubuntu-24.04 ubuntu-24.04-arm; do
    test -s "$out/$runner/SHA256SUMS" || { echo "Missing $runner" >&2; exit 1; }
done
echo "Verified packages in $out"
