#!/bin/bash
# Installs dev-cache signed with a local code-signing certificate, so that
# macOS remembers across rebuilds whether the LaunchAgent may access
# removable volumes (see README.md, "Signing identity"). `make install`
# runs it.
#
#   SIGN_IDENTITY  the certificate's name or SHA-1; "-" signs ad hoc
#                  (default: dev-cache local signing)
#   INSTALL_DIR    where dev-cache goes (default: cargo's bin folder)
#   AGENT_LIST     the LaunchAgent's property list (default: the installed
#                  one; for tests)
set -euo pipefail

identity=${SIGN_IDENTITY:-dev-cache local signing}
identifier=io.github.glockbender.dev-cache
dest_dir=${INSTALL_DIR:-${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}/bin}
repo=$(cd "$(dirname "$0")/.." && pwd)
if [[ ${1:-} == --stage ]]; then
    repo=$PWD
    dest_dir=${2:?missing staging folder}
fi
stage=$repo/target/install-stage
agent_list=${AGENT_LIST:-$HOME/Library/LaunchAgents/$identifier.plist}

# The SHA-1 of each code-signing identity whose name or SHA-1 is $1. No
# `-v`: it lists only trusted identities, and a self-signed one is not.
identities() {
    security find-identity -p codesigning |
        awk -v want="$1" '$1 ~ /^[0-9]+\)$/ && length($2) == 40 {
            name = $0; sub(/^[^"]*"/, "", name); sub(/".*$/, "", name)
            if (name == want || $2 == toupper(want)) print $2
        }' | sort -u
}

# Settle the identity before anything changes: an ad-hoc build where the
# LaunchAgent looks would bring the macOS question back.
sign_with=-
if [[ $identity != - ]]; then
    found=$(identities "$identity")
    if [[ -z $found ]]; then
        echo "install: no code-signing identity \"$identity\" in your keychains." >&2
        echo "Create one as README.md, \"Signing identity\", describes, or run with SIGN_IDENTITY=- to sign ad hoc." >&2
        exit 1
    fi
    if [[ $found == *$'\n'* ]]; then
        echo "install: more than one code-signing identity is named \"$identity\"; set SIGN_IDENTITY to the SHA-1 of the one to use:" >&2
        echo "$found" >&2
        exit 1
    fi
    sign_with=$found
fi

if [[ ${1:-} == --identity ]]; then
    echo "$sign_with"
    exit 0
fi

# Build into a folder of our own: cargo would put an ad-hoc build where
# the LaunchAgent runs it. Its install record is therefore not updated.
# The PATH only keeps cargo from suggesting that folder for it.
if [[ ${1:-} == --stage ]]; then
    # The updater sets private target, build, cargo home and temp folders.
    "${CARGO:-cargo}" build --release --locked
    built=${CARGO_TARGET_DIR:?}/release/dev-cache
else
    unset DEV_CACHE_RELEASE DEV_CACHE_COMMIT DEV_CACHE_DIRTY
    if [[ -n $(git -C "$repo" status --porcelain 2>/dev/null || echo unknown) ]]; then
        export DEV_CACHE_DIRTY=1
    fi
    PATH="$stage/bin:$PATH" cargo install --locked --path "$repo" --root "$stage" --no-track --force
    built=$stage/bin/dev-cache
fi
mkdir -p "$dest_dir"
tmp=$(mktemp "$dest_dir/.dev-cache.XXXXXX")
trap 'rm -f "$tmp"' EXIT
cp "$built" "$tmp"
chmod 755 "$tmp"
codesign --force --sign "$sign_with" --identifier "$identifier" "$tmp"
codesign --verify --strict "$tmp"
# A rename swaps the program in one step: the LaunchAgent, which may start
# at any moment, never runs an unsigned or half-written one.
mv -f "$tmp" "$dest_dir/dev-cache"
trap - EXIT
if [[ ${1:-} == --stage ]]; then exit 0; fi
# Only an enabled job of this copy. An alternate list is a fixture, not
# permission to operate on the user's launchd session.
if [[ -z ${AGENT_LIST:-} && -f $agent_list ]]; then
    "$dest_dir/dev-cache" __renew-service || {
        echo 'Installed, but could not refresh the LaunchAgent. Run dev-cache doctor --fix.' >&2
        exit 1
    }
fi
if [[ $identity == - ]]; then
    echo "installed $dest_dir/dev-cache, signed ad hoc as $identifier"
else
    echo "installed $dest_dir/dev-cache, signed by \"$identity\" as $identifier"
fi
