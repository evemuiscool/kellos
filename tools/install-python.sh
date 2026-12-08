#!/usr/bin/env bash
# Install the CPython built by tools/build-python.sh onto an ext2 image (default disk.img),
# growing the image if needed. In rust-os it then lives at:
#   /disk/bin/python3, /disk/bin/python      (on PATH)
#   /disk/lib/python313.zip                  (standard library)
#   /disk/lib/python3.13/site-packages       (pure-Python packages you add)
# Re-running replaces the interpreter and stdlib and leaves everything else on the disk alone.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
py=$root/third_party/python-root
[ -x "$py/bin/python3" ] || { echo "run tools/build-python.sh first" >&2; exit 1; }
[ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"

want=$((256 * 1024 * 1024))
if [ "$(stat -c %s "$img")" -lt $want ]; then
    e2fsck -fy "$img" >/dev/null || true
    truncate -s $want "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to 256 MiB"
fi

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
# NB: debugfs's mkdir on an existing directory corrupts the filesystem, so check first.
for d in bin lib lib/python3.13 lib/python3.13/lib-dynload lib/python3.13/site-packages; do
    exists "$d" || debugfs -w -R "mkdir $d" "$img" >/dev/null 2>&1
done
for f in bin/python bin/python3 lib/python313.zip; do
    exists "$f" && debugfs -w -R "rm $f" "$img" >/dev/null 2>&1
done
debugfs -w -f - "$img" >/dev/null <<CMDS
write $py/bin/python3 bin/python3
write $py/lib/python313.zip lib/python313.zip
sif bin/python3 mode 0100755
ln bin/python3 bin/python
sif bin/python3 links_count 2
CMDS
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed Python into $img"
