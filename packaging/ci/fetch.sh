#!/usr/bin/env bash
# This step fetches dependencies only. No repository credentials persist into compilation.
set -euo pipefail
url=https://github.com/goshitsarch-eng/GoshUI-GPUI
pin=30594946c431d4bf22a348bbe687b1651be73bc9
export CARGO_NET_GIT_FETCH_WITH_CLI=true GIT_TERMINAL_PROMPT=0
if [[ -n ${GOSHUI_READ_KEY:-} ]]; then
    umask 077
    key=$(mktemp)
    trap 'rm -f "$key"' EXIT
    printf '%s\n' "$GOSHUI_READ_KEY" >"$key"
    unset GOSHUI_READ_KEY
    mkdir -p "$HOME/.ssh"
    curl -fsS https://api.github.com/meta | python -c 'import json,sys
for key in json.load(sys.stdin)["ssh_keys"]:
    print("github.com", key)' >> "$HOME/.ssh/known_hosts"
    export GIT_SSH_COMMAND="ssh -i '$key' -o IdentitiesOnly=yes -o StrictHostKeyChecking=yes"
    export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=url.git@github.com:goshitsarch-eng/GoshUI-GPUI.insteadOf GIT_CONFIG_VALUE_0="$url"
elif [[ -n ${GOSHUI_TOKEN:-} ]]; then
    export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http."$url".extraheader
    GIT_CONFIG_VALUE_0="AUTHORIZATION: basic $(printf 'x-access-token:%s' "$GOSHUI_TOKEN" | base64 | tr -d '\n')"
    export GIT_CONFIG_VALUE_0
    unset GOSHUI_TOKEN
else
    echo '::error::Configure read-only GoshUI access in the desktop-main environment.'
    exit 1
fi
git ls-remote --tags "$url" 'refs/tags/v1.0.0*' | awk -v pin="$pin" '$1 == pin && ($2 == "refs/tags/v1.0.0" || $2 == "refs/tags/v1.0.0^{}") {ok=1} END{exit !ok}'
grep -Fq "$url?tag=v1.0.0#$pin" Cargo.lock
if [[ $1 == fetch ]]; then
    cargo fetch --locked --target "$(rustc -vV | awk '/^host:/{print $2}')"
fi
