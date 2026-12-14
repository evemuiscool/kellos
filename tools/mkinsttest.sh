#!/usr/bin/env bash
# Disks for tests/installer.rs: kellos-install on a disk like the development
# machine's NVMe, from an installer stick.
#
#   tools/mkinsttest.sh make  DIR   DIR/test-inst-{target,payload}.img + checksums
#   tools/mkinsttest.sh check DIR   after the test: Debian intact (shrunk, clean, its
#                                   files there), GRUB's code and the swap untouched,
#                                   Kellos's EFI and data partitions right
#
# target (16 GiB sparse, MBR, like the NVMe before the install):
#   1  83 ext4 "Debian" (active)   sectors 2048 .. 10 GiB         shrunk to 2 GiB
#   2  05 extended                 12 GiB .. 16 GiB
#   5  82 swap (logical)           inside 2                        never written
#   and boot code in sector 0 (GRUB's), never written.
# payload (the installer stick's KELLOS-INSTALL partition, as a whole disk): ext2
#   labelled KELLOS-INSTALL holding manifest, boot/ (bootloader stand-ins, a real ext2
#   ramdisk) and data.img (ext3 KELLOS-DATA with /opt/test/bin/hello).
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
cmd="${1:?make|check}"; dir="${2:?directory}"
t="$dir/test-inst-target.img"; p="$dir/test-inst-payload.img"
G=$((1024 * 1024 * 1024 / 512))   # sectors per GiB
EXT_START=$((12 * G))
region() { dd if="$1" bs=512 skip="$2" count="$3" status=none | sha256sum | cut -d' ' -f1; }
fail() { echo "mkinsttest: $*" >&2; exit 1; }

case "$cmd" in
make)
  rm -f "$t" "$p"
  truncate -s 16G "$t"
  sfdisk -q "$t" <<EOF
label: dos
label-id: 0x4b454c4d
start=2048, size=$((10 * G - 2048)), type=83, bootable
start=$EXT_START, size=$((4 * G)), type=5
start=$((EXT_START + 2048)), size=$((4 * G - 2048)), type=82
EOF
  head -c 440 /dev/zero | tr '\0' '\353' | dd of="$t" bs=1 conv=notrunc status=none
  r="$dir/insttest-debian"; rm -rf "$r"; mkdir -p "$r/etc" "$r/home/joel" "$r/boot/grub"
  echo "13.2" > "$r/etc/debian_version"
  echo "Debian's own file" > "$r/home/joel/keep.txt"
  head -c $((300 * 1024 * 1024)) /dev/urandom > "$r/home/joel/big.bin"   # 300 MiB of data to keep
  sha256sum "$r/home/joel/big.bin" | cut -d' ' -f1 > "$dir/test-inst.bigsum"
  f="$dir/insttest-p1.img"; rm -f "$f"; truncate -s $(( (10 * G - 2048) * 512 )) "$f"
  mke2fs -q -F -t ext4 -L Debian -d "$r" "$f"
  dd if="$f" of="$t" bs=1M seek=1 conv=notrunc,sparse status=none
  rm -rf "$r" "$f"
  f="$dir/insttest-swap.img"; rm -f "$f"; truncate -s $(( (4 * G - 2048) * 512 )) "$f"; chmod 600 "$f"; mkswap -L swap "$f" >/dev/null
  dd if="$f" of="$t" bs=512 seek=$((EXT_START + 2048)) conv=notrunc,sparse status=none; rm -f "$f"
  {
    echo "boot_code $(dd if="$t" bs=1 count=440 status=none | sha256sum | cut -d' ' -f1)"
    echo "ext $(region "$t" "$EXT_START" $((4 * G)))"
  } > "$dir/test-inst.sums"

  # The payload.
  s="$dir/insttest-payload"; rm -rf "$s"; mkdir -p "$s/boot/efi/boot" "$s/rd/etc" "$s/data/opt/test/bin"
  echo "kellos installer test payload" > "$s/manifest"
  echo "bootloader stand-in" > "$s/boot/efi/boot/bootx64.efi"
  echo '{}' > "$s/boot/boot.json"
  printf '\177ELF test kernel' > "$s/boot/kernel-x86_64"
  echo "the installed ramdisk" > "$s/rd/etc/motd"
  mke2fs -q -F -t ext2 -b 1024 -L ramdisk -d "$s/rd" "$s/boot/ramdisk" 8M
  printf '#!/bin/sh\necho hello from the installed data partition\n' > "$s/data/opt/test/bin/hello"
  chmod 755 "$s/data/opt/test/bin/hello"
  mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -d "$s/data" "$s/data.img" 256M
  rm -rf "$s/rd" "$s/data"
  mke2fs -q -F -t ext2 -b 4096 -L KELLOS-INSTALL -d "$s" "$p" 512M
  rm -rf "$s"
  ;;
check)
  get() { grep "^$1 " "$dir/test-inst.sums" | cut -d' ' -f2; }
  [ "$(dd if="$t" bs=1 count=440 status=none | sha256sum | cut -d' ' -f1)" = "$(get boot_code)" ] || fail "the boot code in sector 0 changed"
  [ "$(region "$t" "$EXT_START" $((4 * G)))" = "$(get ext)" ] || fail "the extended partition (swap) changed"
  tbl="$(sfdisk -d "$t")"
  echo "$tbl" | grep -q "start= *2048, size= *$((2 * G)), type=83, bootable" || { echo "$tbl" >&2; fail "partition 1 isn't 2 GiB at 2048, bootable"; }
  esp=$(echo "$tbl" | awk '/type=ef/ { s = $0; sub(/.*start= */, "", s); sub(/,.*/, "", s); z = $0; sub(/.*size= */, "", z); sub(/,.*/, "", z); print s, z }')
  dat=$(echo "$tbl" | awk '/type=7f/ { s = $0; sub(/.*start= */, "", s); sub(/,.*/, "", s); z = $0; sub(/.*size= */, "", z); sub(/,.*/, "", z); print s, z }')
  [ -n "$esp" ] && [ -n "$dat" ] || { echo "$tbl" >&2; fail "no EFI (ef) and data (7f) partitions"; }
  [ "${esp% *}" = $((2 * G + 2048)) ] || fail "the EFI partition starts at ${esp% *}, not right after Debian's"
  x="$dir/insttest-x.img"
  dd if="$t" of="$x" bs=1M skip=1 count=$((2 * 1024)) status=none
  e2fsck -fn "$x" >/dev/null 2>&1 || { e2fsck -fn "$x" >&2 || true; fail "Debian's filesystem isn't clean"; }
  [ "$(debugfs -R "cat /home/joel/keep.txt" "$x" 2>/dev/null)" = "Debian's own file" ] || fail "Debian's keep.txt is gone"
  debugfs -R "dump /home/joel/big.bin $dir/insttest-big.bin" "$x" >/dev/null 2>&1
  [ "$(sha256sum < "$dir/insttest-big.bin" | cut -d' ' -f1)" = "$(cat "$dir/test-inst.bigsum")" ] || fail "Debian's big.bin changed"
  rm -f "$dir/insttest-big.bin"
  dd if="$t" of="$x" bs=512 skip="${esp% *}" count="${esp#* }" status=none
  fsck.fat -n "$x" >/dev/null 2>&1 || fail "the EFI partition fails fsck.fat"
  . "$(dirname "$0")/lib/kellos-esp.sh"; ROOT="$(cd "$(dirname "$0")/.." && pwd)"; kellos_mtools
  [ "$(mtype -i "$x" ::/kernel-x86_64)" = "$(printf '\177ELF test kernel')" ] || fail "no kernel on the EFI partition"
  mtype -i "$x" ::/efi/boot/bootx64.efi | grep -q "bootloader stand-in" || fail "no bootloader on the EFI partition"
  [ "$(dosfslabel "$x" 2>/dev/null | tr -d ' ')" = KELLOS ] || fail "the EFI partition isn't labelled KELLOS"
  mcopy -n -i "$x" ::/ramdisk "$dir/insttest-rd.img"
  uuid=$(debugfs -R "cat /etc/kellos-data" "$dir/insttest-rd.img" 2>/dev/null | sed -n 's/^UUID=//p')
  rm -f "$dir/insttest-rd.img"
  dd if="$t" of="$x" bs=512 skip="${dat% *}" count="${dat#* }" status=none
  e2fsck -fn "$x" >/dev/null 2>&1 || fail "the data partition isn't clean"
  dumpe2fs -h "$x" 2>/dev/null | grep -q "Filesystem volume name: *KELLOS-DATA" || fail "the data partition isn't labelled KELLOS-DATA"
  [ -n "$uuid" ] && dumpe2fs -h "$x" 2>/dev/null | grep -q "Filesystem UUID: *$uuid" || fail "the ramdisk's /etc/kellos-data ($uuid) doesn't name the data partition"
  debugfs -R "cat /opt/test/bin/hello" "$x" 2>/dev/null | grep -q "hello from the installed" || fail "the data partition lacks the payload's files"
  blocks=$(dumpe2fs -h "$x" 2>/dev/null | awk -F: '/^Block count/ { print $2 }' | tr -d ' ')
  [ $(( blocks * 8 )) -ge $(( ${dat#* } - 8 )) ] || fail "the data filesystem ($blocks blocks) doesn't fill its partition"
  rm -f "$x"
  echo "mkinsttest: Debian shrunk and intact, GRUB's code and swap untouched, Kellos installed beside it"
  ;;
*) echo "usage: $0 make|check DIR" >&2; exit 2 ;;
esac
