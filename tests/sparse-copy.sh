#!/usr/bin/env bash
# Checks scripts/sparse-copy.py on a small sparse folder: the copy holds the
# same bytes and stays sparse, symlinks and modes are kept, and an existing
# target is refused. Source and copy share one volume here, so this checks
# the holes, not a move between volumes.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d "${TMPDIR:-/tmp}/sparse-copy-test.XXXXXX")
src="$tmp/src"
dst="$tmp/dst"

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    for dir in "$src" "$dst"; do
        rm -f "$dir/disk.img" "$dir/config.json" "$dir/sub/link"
        rmdir "$dir/sub" "$dir" 2>/dev/null || true
    done
    rmdir "$tmp"
}
trap cleanup EXIT

fail() {
    echo "sparse-copy: $*" >&2
    exit 1
}

mkdir -p "$src/sub"
mkfile -n 256m "$src/disk.img"
dd if=/dev/urandom of="$src/disk.img" bs=1m count=4 seek=100 conv=notrunc 2>/dev/null
printf '{}\n' >"$src/config.json"
chmod 640 "$src/config.json"
ln -s ../config.json "$src/sub/link"

"$root/scripts/sparse-copy.py" "$src" "$dst" >/dev/null

cmp "$src/disk.img" "$dst/disk.img"
cmp "$src/config.json" "$dst/config.json"
[[ "$(readlink "$dst/sub/link")" == ../config.json ]] || fail "symlink not kept"
[[ "$(stat -f %Lp "$dst/config.json")" == 640 ]] || fail "mode not kept"
blocks=$(stat -f %b "$dst/disk.img") # 512-byte blocks
((blocks * 512 < 16 * 1024 * 1024)) || fail "copy is not sparse: $blocks blocks"
if "$root/scripts/sparse-copy.py" "$src" "$dst" 2>/dev/null; then
    fail "an existing target was not refused"
fi
echo "sparse-copy: ok"
