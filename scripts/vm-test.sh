#!/usr/bin/env bash
# Runs the full-path scenarios from DESIGN.md in a disposable tart VM:
# clones the base VM, boots it with the release binary and the host's Go
# toolchain shared read-only, runs tests/vm/guest.sh inside, and deletes the
# clone afterwards whatever happens.
#
#   DEV_CACHE_VM_BASE   base VM to clone (default: base-macos-tahoe-65c3133)
#   DEV_CACHE_VM_KEEP=1 keep the clone for debugging
set -euo pipefail

base=${DEV_CACHE_VM_BASE:-base-macos-tahoe-65c3133}
name="dev-cache-test-$(date +%Y%m%d-%H%M%S)"
root=$(cd "$(dirname "$0")/.." && pwd)
stage=$(mktemp -d "${TMPDIR:-/tmp}/dev-cache-vm.XXXXXX")
log="$root/target/vm-test-$name.log"

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    if [[ "${DEV_CACHE_VM_KEEP:-0}" != 1 ]]; then
        tart stop "$name" >/dev/null 2>&1 || true
        tart delete "$name" >/dev/null 2>&1 || true
    fi
    rm -r "$stage"
}
trap cleanup EXIT

cd "$root"
cargo build --release --locked
cp target/release/dev-cache tests/vm/guest.sh "$stage/"
goroot=$(go env GOROOT)
rustroot=$(rustc --print sysroot)

echo "cloning $base -> $name"
tart clone "$base" "$name"
# git for the swiftpm scenario, where the base VM has no Command Line Tools.
dirs=(--dir="dc:$stage:ro" --dir="go:$goroot:ro" --dir="rust:$rustroot:ro")
clt=/Library/Developer/CommandLineTools
if [[ -x $clt/usr/bin/git ]]; then
    dirs+=(--dir="clt:$clt:ro")
fi
tart run --no-graphics "${dirs[@]}" "$name" >"$stage/run.log" 2>&1 &

echo "waiting for the guest agent"
for _ in $(seq 1 120); do
    if tart exec "$name" /usr/bin/true >/dev/null 2>&1; then
        break
    fi
    sleep 5
done
tart exec "$name" /usr/bin/true

echo "running scenarios; log: $log"
mkdir -p "$(dirname "$log")"
status=0
tart exec "$name" /bin/bash "/Volumes/My Shared Files/dc/guest.sh" 2>&1 | tee "$log" || status=$?
exit "$status"
