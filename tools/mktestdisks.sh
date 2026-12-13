#!/usr/bin/env bash
# Disk images for the Part B tests (image files only; never a real block device):
#
#   target/test-ramdisk.img  8 MiB ext2 "ramdisk" with /hello.txt     (tests/ramdisk.rs)
#   target/test-gpt.img      64 MiB GPT disk: partition 1 "KELLOS" (ext2, /marker.txt),
#                            partition 2 "OTHER" (ext2 too: must NOT be mounted)
#   target/test-nvme.img     32 MiB of zeros, NVMe scratch disk (512-byte sectors)
#   target/test-nvme4k.img   16 MiB of zeros, NVMe scratch namespace (4 KiB sectors)
#   target/test-ext.img      130 MiB GPT disk of ext3/ext4 filesystems (tools/mkexttest.sh)
#   target/test-fat-pristine.img  104 MiB GPT disk of FAT12/16/32 filesystems
#                            (tools/mkfattest.sh; runner.sh copies it to test-fat.img)
#   target/test-usbstick.img 48 MiB GPT disk for the USB stick tests (tests/usbstick*.rs):
#                            1 "OTHER" (Linux data, filled with 0xA5), 2 "KELLOS-LOG"
#                            (the log type: writable), 3 "KELLOS-LOG" with the Linux type
#                            (an impostor: must stay read-only), 4 "KELLOS-DATA" (data
#                            type, ext2 with /hello.txt: writable, mounted at /root),
#                            5 "KELLOS-DATA" with the Linux type (impostor, ext2)
#
# The first three are made once (test-ext.img again when its script changes); the scratch disks are recreated on every call.
#   tools/mktestdisks.sh [target-dir]
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
T="${1:-$(cd "$(dirname "$0")/.." && pwd)/target}"
mkdir -p "$T"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

if [ ! -s "$T/test-ramdisk.img" ]; then
  truncate -s 8M "$tmp/rd.img"
  mkfs.ext2 -q -F -b 1024 -I 128 -O ^dir_index -L ramdisk "$tmp/rd.img" 2>/dev/null
  echo "hello from the ramdisk" > "$tmp/hello.txt"
  debugfs -w -R "write $tmp/hello.txt hello.txt" "$tmp/rd.img" >/dev/null 2>&1
  mv "$tmp/rd.img" "$T/test-ramdisk.img"
fi

if [ ! -s "$T/test-gpt.img" ]; then
  img="$tmp/gpt.img"
  truncate -s 64M "$img"
  sfdisk -q "$img" <<'GPT'
label: gpt
first-lba: 2048
start=2048, size=32768, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="KELLOS"
start=34816, size=32768, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="OTHER"
GPT
  for p in 1 2; do
    label=$([ $p = 1 ] && echo kellos-part || echo other-part)
    truncate -s 16M "$tmp/p$p.img"
    mkfs.ext2 -q -F -b 1024 -I 128 -O ^dir_index -L "$label" "$tmp/p$p.img" 2>/dev/null
    echo "this is the $label filesystem" > "$tmp/marker.txt"
    debugfs -w -R "write $tmp/marker.txt marker.txt" "$tmp/p$p.img" >/dev/null 2>&1
    start=$([ $p = 1 ] && echo 2048 || echo 34816)
    dd if="$tmp/p$p.img" of="$img" bs=512 seek="$start" conv=notrunc status=none
  done
  mv "$img" "$T/test-gpt.img"
fi

if [ ! -s "$T/test-ext.img" ] || [ "$(dirname "$0")/mkexttest.sh" -nt "$T/test-ext.img" ]; then
  "$(dirname "$0")/mkexttest.sh" "$tmp/ext.img"
  mv "$tmp/ext.img" "$T/test-ext.img"
fi

if [ ! -s "$T/test-fat-pristine.img" ] || [ "$(dirname "$0")/mkfattest.sh" -nt "$T/test-fat-pristine.img" ]; then
  "$(dirname "$0")/mkfattest.sh" "$tmp/fat.img"
  mv "$tmp/fat.img" "$T/test-fat-pristine.img"
fi

rm -f "$T/test-nvme.img" "$T/test-nvme4k.img"
truncate -s 32M "$T/test-nvme.img"
truncate -s 16M "$T/test-nvme4k.img"

rm -f "$T/test-usbstick.img"
truncate -s 48M "$tmp/stick.img"
sfdisk -q "$tmp/stick.img" <<'GPT'
label: gpt
first-lba: 2048
start=2048, size=32768, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="OTHER"
start=34816, size=32768, type=20F8B975-F1C5-438A-8C6F-F1ED4FC691A0, name="KELLOS-LOG"
start=67584, size=2048, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="KELLOS-LOG"
start=69632, size=16384, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"
start=86016, size=8192, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="KELLOS-DATA"
GPT
python3 -c "import sys; sys.stdout.buffer.write(b'\xa5' * (16 << 20))" | dd of="$tmp/stick.img" bs=512 seek=2048 conv=notrunc status=none
# The data partitions: ext2 with 4 KiB blocks, as tools/flashusb.sh makes it.
echo "hello from the data partition" > "$tmp/hello.txt"
for p in "69632 16384 kellos-data" "86016 8192 impostor"; do
  set -- $p
  truncate -s $(( $2 * 512 )) "$tmp/data.img"
  mkfs.ext2 -q -F -b 4096 -O ^dir_index -L "$3" "$tmp/data.img"
  debugfs -w -R "write $tmp/hello.txt hello.txt" "$tmp/data.img" >/dev/null 2>&1
  dd if="$tmp/data.img" of="$tmp/stick.img" bs=512 seek="$1" conv=notrunc status=none
  rm -f "$tmp/data.img"
done
mv "$tmp/stick.img" "$T/test-usbstick.img"
