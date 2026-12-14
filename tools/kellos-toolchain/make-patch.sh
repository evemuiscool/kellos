#!/usr/bin/env bash
# Regenerate rust-<version>-kellos.patch from a Rust source tree being worked on.
#
#   tools/kellos-toolchain/make-patch.sh <rustc-src-dir>
#
# The tree must be a git repository whose first commit is the pristine source tarball.
# The patch holds only the hand-made changes: the difference between the pristine
# source after rewrite-cfgs.py and the tree as it is now (build-kellos-toolchain.sh
# runs rewrite-cfgs.py first, then applies the patch).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(cd "$1" && pwd)
ver=$(cut -d" " -f1 "$src/version")
pristine=$(git -C "$src" rev-list --max-parents=0 HEAD)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Vendored crates' .cargo-checksum.json are left out: fix-checksums.py redoes them.
git -C "$src" diff --name-only "$pristine" -- . ':!bootstrap.toml' ':!.kellos-patched' ':!vendor/*/.cargo-checksum.json' > "$tmp/files"
git -C "$src" ls-files --others --exclude-standard -- . ':!bootstrap.toml' ':!build' ':!rustc-ice-*' >> "$tmp/files"
mkdir "$tmp/base"
# The pristine versions of the changed files that existed (new files are absent).
git -C "$src" ls-tree -r --name-only "$pristine" | grep -Fxf "$tmp/files" > "$tmp/existing" || true
[ -s "$tmp/existing" ] && git -C "$src" archive "$pristine" $(cat "$tmp/existing") | tar x -C "$tmp/base"
python3 -I "$here/rewrite-cfgs.py" "$tmp/base" >/dev/null

out=$here/rust-$ver-kellos.patch
: > "$out"
while read -r f; do
    [ -f "$src/$f" ] || continue
    if [ -f "$tmp/base/$f" ]; then
        cmp -s "$tmp/base/$f" "$src/$f" && continue
        diff -u --label "a/$f" --label "b/$f" "$tmp/base/$f" "$src/$f" >> "$out" || true
    else
        diff -u --label /dev/null --label "b/$f" /dev/null "$src/$f" >> "$out" || true
    fi
done < <(sort -u "$tmp/files")
echo "make-patch: $(grep -c '^+++ ' "$out") files -> $out"
