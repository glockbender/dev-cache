#!/usr/bin/env bash
# Runs the full-path scenarios from DESIGN.md in a disposable tart VM:
# clones the base VM, boots it with the release binary and the host's Go
# toolchain shared read-only, runs tests/vm/guest.sh inside, and deletes the
# clone afterwards whatever happens.
#
#   DEV_CACHE_VM_BASE   base VM to clone (default: base-macos-tahoe-65c3133)
#   DEV_CACHE_VM_KEEP=1 keep the clone for debugging
#   DEV_CACHE_VM_ONLY   scenarios to run, by their numbers in guest.sh, such
#                       as "3c 4": to try a fix. Only a run of all of them
#                       says that a change is ready.
set -euo pipefail

base=${DEV_CACHE_VM_BASE:-base-macos-tahoe-65c3133}
name="dev-cache-test-$(date +%Y%m%d-%H%M%S)"
root=$(cd "$(dirname "$0")/.." && pwd)

# Over several lines too: without -d, read stops at the first. At the end of its
# input it returns 1.
read -rd '' -a only <<<"${DEV_CACHE_VM_ONLY:-}" || true
known=$(sed -n 's/^if want \(.*\); then$/\1/p' "$root/tests/vm/guest.sh" | xargs)
# macOS bash 3.2 treats an empty array as unset under set -u.
for one in ${only[@]+"${only[@]}"}; do
    if [[ " $known " != *" $one "* ]]; then
        echo "no scenario $one; there are: $known" >&2
        exit 2
    fi
done

stage=$(mktemp -d "${TMPDIR:-/tmp}/dev-cache-vm.XXXXXX")
log="$root/target/vm-test-$name.log"

# The load averages over 1, 5 and 15 minutes. The scenarios wait with time
# limits, so on a loaded Mac one can fail with nothing wrong in it.
load() {
    LC_ALL=C sysctl -n vm.loadavg | tr -d '{}' | xargs
}

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    local status=$?
    if ((status != 0)); then
        echo "failed (exit $status); load average now: $(load), at the start: $load_at_start; cores: $cores"
    fi
    if [[ "${DEV_CACHE_VM_KEEP:-0}" != 1 ]]; then
        tart stop "$name" >/dev/null 2>&1 || true
        tart delete "$name" >/dev/null 2>&1 || true
    fi
    rm -r "$stage"
}
cores=unknown
load_at_start=unknown
trap cleanup EXIT
cores=$(sysctl -n hw.ncpu)
load_at_start=$(load)

echo "load average: $load_at_start; cores: $cores"
if awk -v load="${load_at_start%% *}" -v cores="$cores" 'BEGIN { exit !(load > cores) }'; then
    echo "warning: the load is above the number of cores; a scenario may fail on timing alone"
fi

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
tart exec "$name" /bin/bash "/Volumes/My Shared Files/dc/guest.sh" ${only[@]+"${only[@]}"} 2>&1 | tee "$log" || status=$?
exit "$status"
