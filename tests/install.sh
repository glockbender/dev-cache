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

# A LaunchAgent that runs the program being replaced keeps its old list.
echo "<string>$tmp/bin/dev-cache</string>" >"$tmp/list"
SIGN_IDENTITY=- INSTALL_DIR="$tmp/bin" AGENT_LIST="$tmp/list" \
    "$root/scripts/install.sh" >"$tmp/out" 2>&1 ||
    fail "ad-hoc install failed: $(tail -3 "$tmp/out")"
grep -qF 'dev-cache doctor --fix' "$tmp/out" ||
    fail "did not say how to renew the LaunchAgent's list: $(tail -3 "$tmp/out")"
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

echo "install-test: ok"
