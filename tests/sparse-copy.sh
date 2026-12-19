#!/usr/bin/env bash
# Checks scripts/sparse-copy.py on small folders: the copy holds the same
# bytes and stays sparse, symlinks (to folders too) and modes are kept, a run
# that fails leaves only DST.partial and says so in one line, and an existing
# target is refused. Source and copy share one volume here, so this checks
# the holes, not a move between volumes.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
copy="$root/scripts/sparse-copy.py"
base=${TMPDIR:-/tmp}
tmp=$(mktemp -d "${base%/}/sparse-copy-test.XXXXXX") # no // in paths the script prints
src="$tmp/src"
dst="$tmp/dst"

# shellcheck disable=SC2329 # invoked by the EXIT trap
cleanup() {
    chmod -R u+rwx "$tmp" 2>/dev/null || true
    find "$tmp" \( -type f -o -type l \) -exec rm -f {} +
    find "$tmp" -depth -type d -exec rmdir {} +
}
trap cleanup EXIT

fail() {
    echo "sparse-copy: $*" >&2
    exit 1
}

# Runs the copy, expecting it to fail with one line that names no traceback;
# prints that line.
copy_fails() {
    local err
    if err=$("$copy" "$1" "$2" 2>&1 >/dev/null); then
        fail "copying $1 succeeded"
    fi
    [[ $err != *Traceback* && $(wc -l <<<"$err") -eq 1 ]] || fail "not one clear line: $err"
    echo "$err"
}

mkdir -p "$src/sub"
mkfile -n 256m "$src/disk.img"
dd if=/dev/urandom of="$src/disk.img" bs=1m count=4 seek=100 conv=notrunc 2>/dev/null
printf '{}\n' >"$src/config.json"
chmod 640 "$src/config.json"
ln -s ../config.json "$src/sub/link"
ln -s sub "$src/dirlink"
ln -s missing "$src/broken"

out=$("$copy" "$src" "$dst")
[[ $out == "copied 2 files and 3 symlinks"* ]] || fail "unexpected summary: $out"
[[ ! -e "$dst.partial" ]] || fail "the partial copy was left behind"
cmp "$src/disk.img" "$dst/disk.img"
cmp "$src/config.json" "$dst/config.json"
[[ "$(readlink "$dst/sub/link")" == ../config.json ]] || fail "symlink not kept"
[[ "$(readlink "$dst/dirlink")" == sub ]] || fail "symlink to a folder not kept"
[[ "$(readlink "$dst/broken")" == missing ]] || fail "dangling symlink not kept"
[[ "$(stat -f %Lp "$dst/config.json")" == 640 ]] || fail "mode not kept"
blocks=$(stat -f %b "$dst/disk.img") # 512-byte blocks
((blocks * 512 < 16 * 1024 * 1024)) || fail "copy is not sparse: $blocks blocks"
copy_fails "$src" "$dst" >/dev/null

# A folder that cannot be read stops the copy; only DST.partial remains.
mkdir -p "$tmp/locked/inner"
printf 'x\n' >"$tmp/locked/a"
chmod 000 "$tmp/locked/inner"
err=$(copy_fails "$tmp/locked" "$tmp/locked-copy")
[[ $err == *"partial copy is at $tmp/locked-copy.partial, trash it" ]] || fail "partial path not named: $err"
[[ ! -e "$tmp/locked-copy" && -d "$tmp/locked-copy.partial" ]] || fail "a failed copy looks complete"
err=$(copy_fails "$tmp/locked" "$tmp/locked-copy")
[[ $err == *"left by a copy that did not finish"* ]] || fail "an old partial copy was not refused: $err"

# A source that cannot be listed fails before anything is made.
chmod 000 "$tmp/locked"
err=$(copy_fails "$tmp/locked" "$tmp/unlisted-copy")
[[ ! -e "$tmp/unlisted-copy" && ! -e "$tmp/unlisted-copy.partial" ]] || fail "an unlisted source left a copy"
[[ $err != *partial* ]] || fail "names a partial copy that does not exist: $err"
echo "sparse-copy: ok"
