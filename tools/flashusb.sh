#!/usr/bin/env bash
# Write target/usb/kellos-usb.img (tools/mkusb.sh) to a USB stick, keeping the
# stick's KELLOS-DATA partition: the ext2 filesystem kellos mounts at /data, with
# /root, /home, /usr/local, /opt, /var and /etc kept on it (docs/persistence.md), so
# they survive reboots and reflashing.
#
#   sudo tools/flashusb.sh /dev/sdX [--data-size SIZE] [--wipe-data] [--yes]
#   (or /dev/disk/by-id/usb-..., which names the stick for good)
#
# Layout after flashing:
#   1 EFI system partition (bootloader, kernel, ramdisk)    \  from the image,
#   2 KELLOS-LOG (16 MiB kernel log, tools/usblog.py)         /  rewritten every flash
#   3 KELLOS-DATA (ext2, /data on kellos), starting at 4 GiB: kept as it is when the
#     stick already has one there; otherwise made (--data-size, default 8 GiB, or
#     "rest" for the rest of the stick) and formatted.
#
# The ramdisk written to the stick gets /etc/kellos-data naming that data partition's
# filesystem, so the stick uses its own /data even with an internal install attached.
#
# The kernel writes only partitions 2 and 3 of the stick (block.rs): name and type GUID
# must both match. A kept data partition is checked (and repaired) with e2fsck -p,
# since kellos on bare metal is usually switched off without unmounting. On kellos,
# `sync` or `reboot` first is kinder to it (writeback also runs every 5 s).
#
#   --wipe-data  make the data partition afresh even if one exists (erases /data: /root, /usr/local, /etc, ...)
#   --yes        don't ask before writing
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMG="$ROOT/target/usb/kellos-usb.img"
. "$ROOT/tools/lib/kellos-esp.sh"
DATA_TYPE=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC   # block::GUID_KELLOS_DATA
DATA_NAME=KELLOS-DATA
OLD_DATA_NAME=RUSTOS-DATA                          # sticks flashed before the rename: kept, relabelled
DATA_START=$((4 << 21))                           # 4 GiB, in 512-byte sectors

dev="" data_size=8G wipe=false yes=false
while [ $# -gt 0 ]; do
  case "$1" in
    --data-size) data_size="$2"; shift 2 ;;
    --wipe-data) wipe=true; shift ;;
    --yes|-y) yes=true; shift ;;
    -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
    /dev/*) dev="$1"; shift ;;
    *) echo "flashusb: unknown argument $1" >&2; exit 1 ;;
  esac
done
die() { echo "flashusb: $*" >&2; exit 1; }
[ -n "$dev" ] || die "which stick? e.g. sudo $0 /dev/sdX (see lsblk)"
[ "$(id -u)" = 0 ] || die "run it as root (sudo $0 $dev ...)"
[ -f "$IMG" ] || die "no $IMG: run tools/mkusb.sh first"
[ -b "$dev" ] || die "$dev is not a block device"
dev=$(readlink -f "$dev")   # /dev/disk/by-id/usb-... -> /dev/sdX

# Only a whole USB disk, nothing of it mounted, not the disk holding /.
[ "$(lsblk -dno TYPE "$dev")" = disk ] || die "$dev is not a whole disk (give /dev/sdX, not a partition)"
[ "$(lsblk -dno TRAN "$dev")" = usb ] || die "$dev is not a USB disk (transport: $(lsblk -dno TRAN "$dev"))"
if lsblk -nro MOUNTPOINTS "$dev" | grep -q .; then
  die "$dev has mounted partitions: unmount them first ($(lsblk -nro MOUNTPOINTS "$dev" | grep . | tr '\n' ' '))"
fi
rootdisk=$(lsblk -nro PKNAME "$(findmnt -nvo SOURCE /)" 2>/dev/null || true)
[ "/dev/$rootdisk" != "$dev" ] || die "$dev holds this machine's / filesystem"

dev_sectors=$(blockdev --getsz "$dev")
img_bytes=$(stat -c %s "$IMG")
img_sectors=$(( (img_bytes + 511) / 512 ))
[ "$img_sectors" -lt "$DATA_START" ] || die "the image ($((img_bytes >> 20)) MiB) reaches the data partition at 4 GiB"

# An existing data partition (name and type both ours; the old name counts too).
old=$(sfdisk -J "$dev" 2>/dev/null | python3 -c '
import json, sys
try: t = json.load(sys.stdin)["partitiontable"]
except Exception: sys.exit(0)
for p in t.get("partitions", []):
    if p.get("name") in sys.argv[1].split(",") and p.get("type", "").upper() == sys.argv[2]:
        print(p["start"], p["size"]); break
' "$DATA_NAME,$OLD_DATA_NAME" "$DATA_TYPE" || true)

keep=false
if [ -n "$old" ] && ! $wipe; then
  read -r start size <<< "$old"
  [ "$start" -ge "$img_sectors" ] || die "the existing data partition starts at sector $start, inside the new image; --wipe-data to remake it"
  [ $((start + size)) -le $((dev_sectors - 34)) ] || die "the existing data partition runs past the end of $dev"
  keep=true
else
  start=$DATA_START
  last=$((dev_sectors - 34 - 1))                 # room for the backup GPT
  avail=$(( (last + 1 - start) / 2048 * 2048 ))
  if [ "$data_size" = rest ]; then size=$avail
  else size=$(( $(numfmt --from=iec "$data_size") / 512 / 2048 * 2048 )); fi
  [ "$size" -gt $((256 << 11)) ] || die "data partition would be under 256 MiB"
  [ "$size" -le "$avail" ] || die "$dev is $((dev_sectors >> 11)) MiB: no room for a $data_size data partition at 4 GiB (try --data-size rest)"
fi

# The data filesystem's UUID, for the ramdisk's /etc/kellos-data.
if $keep; then
  uuid=""
  for p in $(lsblk -nrpo NAME "$dev" | tail -n +2); do
    [ "$(cat "/sys/class/block/$(basename "$p")/start" 2>/dev/null)" = "$start" ] && uuid="$(blkid -s UUID -o value "$p" 2>/dev/null || true)"
  done
  [ -n "$uuid" ] || die "can't read the UUID of the data partition at sector $start"
else
  uuid="$(new_uuid)"
fi
kellos_mtools
flash_img="$(mktemp --tmpdir kellos-flash.XXXXXX.img)"
trap 'rm -f "$flash_img"' EXIT
cp "$IMG" "$flash_img"
esp_set_image_uuid "$flash_img" "$uuid" || die "can't write /etc/kellos-data into the image's ramdisk"

echo "Stick:  $dev  $(lsblk -dno SIZE,MODEL "$dev" | xargs)"
echo "Image:  $IMG ($((img_bytes >> 20)) MiB) -> partitions 1-2"
if $keep; then echo "Data:   keeping KELLOS-DATA at sector $start, $((size >> 11)) MiB (your /data, UUID $uuid)"
else echo "Data:   NEW KELLOS-DATA at sector $start, $((size >> 11)) MiB, formatted ext2"; fi
echo "Everything else on $dev is erased."
if ! $yes; then
  read -r -p "Type yes to write $dev: " ans
  [ "$ans" = yes ] || die "not written"
fi

dd if="$flash_img" of="$dev" bs=4M conv=fsync status=progress
sfdisk -q --relocate gpt-bak-std "$dev" 2>/dev/null
echo "start=$start, size=$size, type=$DATA_TYPE, name=\"$DATA_NAME\"" | sfdisk -q --append "$dev"
partprobe "$dev" 2>/dev/null || blockdev --rereadpt "$dev" || true
udevadm settle 2>/dev/null || true

# The partition node: the one starting at $start.
part=""
for p in $(lsblk -nrpo NAME "$dev" | tail -n +2); do
  [ "$(cat "/sys/class/block/$(basename "$p")/start" 2>/dev/null)" = "$start" ] && part=$p
done
[ -n "$part" ] || die "data partition not found after writing the table (replug the stick and re-run)"

if $keep; then
  set +e; e2fsck -p "$part"; rc=$?; set -e
  case $rc in
    0) echo "data: $part clean" ;;
    1|2) echo "data: $part had errors, repaired by e2fsck" ;;
    *) die "e2fsck on $part exit code $rc: run e2fsck -f $part by hand, or --wipe-data" ;;
  esac
else
  mkfs.ext2 -q -F -b 4096 -O ^dir_index -L kellos-data -U "$uuid" "$part"
  echo "data: $part formatted"
fi
sync
echo
sfdisk -l "$dev" | sed -n '/^Device/,$p'
echo
echo "Done. Boot it; /data is the data partition (/root, /usr/local, /etc, ... on it). Read the kernel log back with: sudo tools/usblog.py"
