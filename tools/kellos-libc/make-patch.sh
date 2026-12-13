#!/usr/bin/env bash
# Regenerate musl-1.2.5-kellos.patch from a musl source tree being worked on.
#
#   tools/kellos-libc/make-patch.sh <musl-src-dir>
#
# The tree must be a git repository whose first commit is the pristine musl tarball
# (tar xf musl-1.2.5.tar.gz; git init; git add -A; git commit). The patch is the
# difference between that commit and the working tree, in git's format (it renames
# a few .s files to .S), except arch/x86_64/bits/syscall.h.in: that one is generated
# from src/abi/kellos.tbl at build time (gen-syscalls.py), never patched.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
src=$(cd "$1" && pwd)
pristine=$(git -C "$src" rev-list --max-parents=0 HEAD)
out=$here/musl-$(cat "$src/VERSION")-kellos.patch
git -C "$src" add -A -- . ':!arch/x86_64/bits/syscall.h.in' ':!config.mak' ':!obj' ':!lib'
git -C "$src" diff --cached -M --no-color "$pristine" -- . ':!arch/x86_64/bits/syscall.h.in' > "$out"
echo "make-patch: $(grep -c '^diff --git' "$out") files -> $out"
