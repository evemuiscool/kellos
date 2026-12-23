#!/usr/bin/env bash
# Install the kpkg packages of a directory (tools/fetch-packages.sh) on a Kellos data
# partition, as `kpkg install` on Kellos would: kpkg there knows them, and upgrades them.
#
#   sudo tools/install-packages.sh --data /dev/sdXN DIR         (not mounted)
#   tools/install-packages.sh --data IMG [--offset BYTES] DIR   (image)
#
# Files at the packages' paths that no package owns (tools/install-git.sh's CA bundle)
# are replaced; packages already there in the same version are left alone. The
# dynamic linker's cache is made here, and again by Kellos at every boot. tools/install-disk.sh and mkinstaller.sh run this.
set -euo pipefail
umask 022
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
die() { echo "install-packages: $*" >&2; exit 1; }
[ "${1:-}" = --data ] && [ $# -ge 3 ] || die "usage: --data PARTITION|IMAGE [--offset BYTES] DIR"
data="$2" offset=0; shift 2
[ "$1" = --offset ] && { offset="$2"; shift 2; }
dir="$(cd "${1:?which directory of packages?}" && pwd)"
shopt -s nullglob
files=("$dir"/*.kpkg)
[ ${#files[@]} -gt 0 ] && [ -x "$dir/kpkg" ] || die "no packages in $dir (tools/fetch-packages.sh)"

mnt=""
tmp="$(mktemp -d)"
trap '[ -z "$mnt" ] || ! mountpoint -q "$mnt" || umount "$mnt"; rm -rf "$tmp"' EXIT
add() { # root
  # kpkg wants a list of repositories, which a partition Kellos hasn't booted from yet
  # lacks: an empty one for now (Kellos writes its own at the first boot).
  local rc=0 repos="$1/etc/kpkg/repos" made=false
  [ -e "$repos" ] || { made=true; mkdir -p "$1/etc/kpkg"; : > "$repos"; }
  "$dir/kpkg" --root "$1" --force install "${files[@]}" > "$tmp/log" 2>&1 || rc=$?
  ! $made || { rm -f "$repos"; rmdir "$1/etc/kpkg" 2>/dev/null || true; }
  [ $rc = 0 ] || { cat "$tmp/log" >&2; die "kpkg failed"; }
}
if [ -b "$data" ]; then
  [ "$(id -u)" = 0 ] || die "--data $data needs root (sudo)"
  fstype="$(blkid -s TYPE -o value "$data")"
  { [ "$fstype" = ext3 ] || [ "$fstype" = ext2 ]; } && [ "$(blkid -s LABEL -o value "$data")" = KELLOS-DATA ] \
    || die "$data is not an ext3 KELLOS-DATA partition"
  [ -z "$(lsblk -nro MOUNTPOINTS "$data" | grep .)" ] || die "$data is mounted: unmount it first"
  mnt="$tmp/mnt"; mkdir "$mnt"
  mount -t "$fstype" "$data" "$mnt"
  # root/ must exist before Kellos's first boot lays the partition out (src/persist.rs).
  [ -d "$mnt/root" ] || install -d -m 700 "$mnt/root"
  add "$mnt"
  sync; umount "$mnt"; mnt=""
else
  [ -f "$data" ] || die "$data is neither a partition nor an image file"
  fs="$data?offset=$offset"
  [ "$(debugfs -R stats "$fs" 2>/dev/null | sed -n 's/^Filesystem volume name: *//p')" = KELLOS-DATA ] \
    || die "$data (offset $offset) is not KELLOS-DATA"
  # What kpkg already knows there, then the changes back with debugfs. Unpacked beside
  # the image: too big for /tmp.
  rm -rf "$tmp"; tmp="$(mktemp -d "$(dirname "$data")/.packages.XXXXXX")"
  st="$tmp/stage"; mkdir -p "$st/etc" "$st/var/lib/kpkg"
  debugfs -R "rdump /var/lib/kpkg/installed $st/var/lib/kpkg" "$fs" >/dev/null 2>&1 || true
  debugfs -R "dump /etc/ld.so.conf $st/etc/ld.so.conf" "$fs" >/dev/null 2>&1 || true
  [ -s "$st/etc/ld.so.conf" ] || rm -f "$st/etc/ld.so.conf"
  add "$st"
  # The linker cache stays: right for the packages until the first boot has made its own.
  rm -rf "$st/var/cache" "$st/var/lib/kpkg/lock"
  debugfs -R "stat /root" "$fs" 2>/dev/null | grep -q '^Inode:' || debugfs -w -f - "$fs" >/dev/null 2>&1 <<CMDS
mkdir /root
sif /root mode 040700
CMDS
  python3 -I "$ROOT/tools/e2push.py" "$fs" "$st" >/dev/null
  e2fsck -fn "$fs" >/dev/null 2>&1 || die "$data fails e2fsck after writing"
fi
names=(); for f in "${files[@]}"; do f="${f##*/}"; names+=("${f%.kpkg}"); done
echo "installed ${names[*]} on $data"
