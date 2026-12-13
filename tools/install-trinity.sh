#!/usr/bin/env bash
# Build Trinity, the Linux syscall fuzzer (github.com/kernelslacker/trinity), as a static
# glibc binary and install it onto an ext2 image (default disk.img). In rust-os it is
#   /disk/bin/trinity          (on PATH)
#   /disk/trinity/             a scratch directory to run it in (its victim files, logs)
# The source is cloned into third_party/trinity-src (pinned below; TRINITY_REV=... to
# change) and built there. ~/rust-os-fuzz/trinity.sh boots rust-os and runs it.
#
#   tools/install-trinity.sh [image]
#
# Re-running rebuilds if needed and replaces the binary; everything else on the disk stays.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
src=$root/third_party/trinity-src
rev=${TRINITY_REV:-25841125e}
[ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"

if [ ! -d "$src/.git" ]; then
    git clone -q https://github.com/kernelslacker/trinity.git "$src"
fi
if [ "$(git -C "$src" rev-parse HEAD)" != "$(git -C "$src" rev-parse "$rev^{commit}")" ]; then
    git -C "$src" fetch -q origin || true
    git -C "$src" checkout -q "$rev"
fi
# Static: rust-os runs it without any of the host's shared libraries. The Makefile appends
# its own flags to LDFLAGS from the environment (passing it on the make command line would
# replace them).
if [ ! -x "$src/trinity" ] || [ -n "$(find "$src" -name '*.[ch]' -newer "$src/trinity" -print -quit)" ]; then
    ( cd "$src" && { [ -f config.h ] || ./configure >/dev/null; } && LDFLAGS=-static make -s -j"$(nproc)" >/dev/null 2>"$src/build.log" ) \
        || { cat "$src/build.log" >&2; echo "install-trinity: build failed" >&2; exit 1; }
fi
file "$src/trinity" | grep -q 'statically linked' || { echo "install-trinity: $src/trinity is not static" >&2; exit 1; }

size=$(stat -c %s "$src/trinity")
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 }') * $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 }') ))
if [ "$free" -lt $((size + 64 * 1024 * 1024)) ]; then
    e2fsck -fy "$img" >/dev/null || true
    new=$(( $(stat -c %s "$img") + size + 128 * 1024 * 1024 ))
    truncate -s $new "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to $((new >> 20)) MiB"
fi

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
# NB: debugfs's mkdir on an existing directory corrupts the filesystem, so check first.
for d in bin trinity; do
    exists "$d" || debugfs -w -R "mkdir $d" "$img" >/dev/null 2>&1
done
debugfs -w -R "sif trinity mode 040777" "$img" >/dev/null 2>&1
exists bin/trinity && debugfs -w -R "rm bin/trinity" "$img" >/dev/null 2>&1
debugfs -w -f - "$img" >/dev/null 2>&1 <<CMDS
write $src/trinity bin/trinity
sif bin/trinity mode 0100755
CMDS
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed Trinity ($(git -C "$src" log -1 --format=%h), $((size >> 20)) MiB) into $img"
