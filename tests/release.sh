#!/bin/bash
# Exercise the release entry point without contacting a remote, publishing
# anything, or making even a local tag.
set -euo pipefail
tmp=$(mktemp -d "${TMPDIR:-/tmp}/release-test.XXXXXX")
# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    find "$tmp" -type f -exec rm -f {} +
    find "$tmp" -depth -type d -exec rmdir {} +
}
trap cleanup EXIT
mkdir "$tmp"/{scripts,src,bin}
cp Cargo.toml Cargo.lock Makefile .coverage-floor "$tmp"
cp scripts/release.sh "$tmp/scripts"
touch "$tmp/src/main.rs"
cat >"$tmp/bin/git" <<'SH'
#!/bin/bash
case $1 in
    status|check-ref-format) ;;
    show-ref|diff) exit 1 ;;
    ls-remote) printf 'abc\trefs/tags/v1.9.9\n' ;;
    commit|tag) echo "$*" >>actions ;;
    *) exit 2 ;;
esac
SH
cat >"$tmp/bin/make" <<'SH'
#!/bin/bash
echo "$*" >>actions
[[ $1 == check ]]
SH
chmod +x "$tmp"/bin/*
(
    cd "$tmp"
    export PATH="$tmp/bin:$PATH"
    for version in 1.9.9 1.8.12 01.10.0; do
        if /usr/bin/make release VERSION="$version" >out 2>&1; then
            echo "release unexpectedly accepted $version" >&2
            exit 1
        fi
    done
    [[ ! -e actions ]]
    /usr/bin/make release VERSION=1.10.0 >out
    grep -qx 'version = "1.10.0"' Cargo.toml
    grep -A1 '^name = "dev-cache"$' Cargo.lock | grep -qx 'version = "1.10.0"'
    diff - actions <<'EXPECTED'
check
commit -m Release v1.10.0 -- Cargo.toml Cargo.lock
tag -a v1.10.0 -m dev-cache v1.10.0 HEAD
EXPECTED
)
echo 'release-test: ok'
