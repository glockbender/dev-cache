#!/usr/bin/env bash
# Checks scripts/install.sh without a certificate: an ad-hoc install into a
# temporary folder gets the fixed identifier, a signature that binds the
# embedded Info.plist, and leaves no temporary file,
# and an identity that is not in the keychains stops the script before it
# creates anything. Signing with a real certificate needs one in the
# keychain, so it is checked by hand (see README).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
base=${TMPDIR:-/tmp}
tmp=$(mktemp -d "${base%/}/install-test.XXXXXX")

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    find "$tmp" \( -type f -o -type l \) -exec rm -f {} +
    find "$tmp" -depth -type d -exec rmdir {} +
}
trap cleanup EXIT

fail() {
    echo "install-test: $*" >&2
    exit 1
}

# An alternate property list must never reach the live launchd session.
echo "<string>$tmp/bin/dev-cache</string>" >"$tmp/list"
SIGN_IDENTITY=- INSTALL_DIR="$tmp/bin" AGENT_LIST="$tmp/list" \
    "$root/scripts/install.sh" >"$tmp/out" 2>&1 ||
    fail "ad-hoc install failed: $(tail -3 "$tmp/out")"

# Read whole first: grep -q would stop at the match and close the pipe, and
# codesign, still writing, would end with SIGPIPE, which pipefail fails.
signature=$(codesign -dv "$tmp/bin/dev-cache" 2>&1) || fail "codesign cannot read the installed program: $signature"
grep -qx 'Identifier=io.github.glockbender.dev-cache' <<<"$signature" ||
    fail "the installed program does not carry the fixed identifier"
codesign --verify --strict "$tmp/bin/dev-cache" || fail "the installed program does not verify"
# Agent Watch reads the embedded Info.plist; the signature must cover it.
grep -qx 'Info.plist entries=3' <<<"$signature" ||
    fail "the signature does not bind the embedded Info.plist"
"$tmp/bin/dev-cache" --version >/dev/null || fail "the installed program does not run"
left=$(find "$tmp/bin" -mindepth 1 ! -name dev-cache)
[[ -z $left ]] || fail "left behind: $left"

if SIGN_IDENTITY="no such identity $$" INSTALL_DIR="$tmp/none" \
    "$root/scripts/install.sh" >"$tmp/out" 2>&1; then
    fail "a missing identity did not stop the install"
fi
grep -q 'no code-signing identity' "$tmp/out" || fail "unexpected message: $(cat "$tmp/out")"
[[ ! -e $tmp/none ]] || fail "a missing identity still created $tmp/none"

# Record what would be run, with a matching list in an isolated HOME.
(
    export HOME="$tmp/fixture" SIGN_IDENTITY=- INSTALL_DIR="$tmp/mock"
    mkdir -p "$HOME"/{Library/LaunchAgents,scripts,target/install-stage/bin,bin}
    cp "$root/scripts/install.sh" "$HOME/scripts/"
    touch "$HOME/Library/LaunchAgents/io.github.glockbender.dev-cache.plist"
    for tool in cargo codesign; do
        printf '#!/bin/sh\nexit 0\n' >"$HOME/bin/$tool"
    done
    cat >"$HOME/target/install-stage/bin/dev-cache" <<'SH'
#!/bin/sh
echo "$*" >>"$HOME/called"
SH
    chmod +x "$HOME"/bin/*
    export PATH="$HOME/bin:$PATH"
    AGENT_LIST="$tmp/list" "$HOME/scripts/install.sh" >/dev/null
    [[ ! -e $HOME/called ]] || fail "the fixture reached service renewal"
    AGENT_LIST="" "$HOME/scripts/install.sh" >/dev/null
    [[ $(cat "$HOME/called") == __renew-service ]] || fail "service renewal not requested"
)
echo "install-test: ok"
