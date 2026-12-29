#!/usr/bin/env bash
# Prepare one local release commit and annotated tag; never publish them.
set -euo pipefail
cd "$(dirname "$0")/.."
version=${1:-}
number='(0|[1-9][0-9]*)'
fail() { echo "release: $*" >&2; exit 1; }
[[ $version =~ ^$number\.$number\.$number$ ]] || fail 'use make release VERSION=X.Y.Z'
tag="v$version"
[[ -z $(git status --porcelain) ]] || fail "start with a clean checkout"
git check-ref-format "refs/tags/$tag"
if git show-ref --verify --quiet "refs/tags/$tag"; then fail "$tag already exists"; fi
remote=$(git ls-remote --tags https://github.com/glockbender/dev-cache.git 'v*')
if awk -v want="$version" '
    BEGIN {split(want, v, ".")}
    $2 ~ /^refs\/tags\/v[0-9]+\.[0-9]+\.[0-9]+$/ {
        sub(/^refs\/tags\/v/, "", $2)
        split($2, old, ".")
        for (i=1; i<=3; i++) {
            if (old[i]+0 < v[i]+0) break
            if (old[i]+0 > v[i]+0 || i==3) { found=1; break }
        }
    }
    END {exit !found}
' <<<"$remote"; then fail 'choose a version newer than the existing releases'; fi
# Change just this package, including its entry in the locked dependency list.
for file in Cargo.toml Cargo.lock; do
    sed -i '' "/^name = \"dev-cache\"$/ {
        n
        s/^version = .*/version = \"$version\"/
    }" "$file"
done
cargo metadata --locked --no-deps --format-version 1 | grep -F "\"name\":\"dev-cache\",\"version\":\"$version\"" >/dev/null ||
    fail "could not set the package version"
make check
if ! git diff --quiet -- Cargo.toml Cargo.lock; then
    git commit -m "Release $tag" -- Cargo.toml Cargo.lock
fi
git tag -a "$tag" -m "dev-cache $tag" HEAD
echo "Prepared $tag locally. Nothing was pushed."
