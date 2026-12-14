#!/usr/bin/env bash
# Disks for tests/mbr.rs: Kellos installed on an MBR disk next to Linux, as on the
# development machine's NVMe (Debian on p1, booting from the MBR in legacy BIOS mode).
#
#   tools/mkmbrtest.sh make  DIR   make DIR/test-mbr-{a,b,c}.img and their checksums
#   tools/mkmbrtest.sh check DIR   after the test: nothing outside the write windows
#                                  changed, the data partition is clean and holds the
#                                  test's files
#
# a (200 MiB, MBR, like the real disk after the user's install):
#   1  83 ext4 "Debian" (active)    sectors   2048 +65536   never written
#   2  05 extended                            67584 +34816
#   5  82 swap (logical)                      69632 +32768   never written
#   3  ef FAT32 EFI system "KELLOS"          102400 +81920   Kellos's: mounted at /boot
#   4  7f ext3 "KELLOS-DATA"                 184320 +225280  the data partition
#   and boot code in sector 0 (stands for GRUB's), never written.
# b (64 MiB, MBR): partitions that must NOT count as Kellos's:
#   1  83 ext3 "KELLOS-DATA"   (right label, Linux's type)
#   2  7f ext3 "NOT-KELLOS"    (right type, wrong label)
#   3  ef FAT16 "SYSTEM"       (an EFI partition of another OS)
# c (64 MiB, GPT, an internal disk with a GPT install, like the 2 TB HDD option):
#   1  Linux "Linux" ext3, 2  KELLOS-DATA (our type GUID) ext3. Only its sector 0 of
#   partition 2 (ext2's unused boot block) is written by the test.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
cmd="${1:?make|check}"; dir="${2:?directory}"
a="$dir/test-mbr-a.img"; b="$dir/test-mbr-b.img"; c="$dir/test-mbr-c.img"
UUID_A=4b454c4c-0000-4000-8000-00000000000a
UUID_B=4b454c4c-0000-4000-8000-00000000000b
UUID_C=4b454c4c-0000-4000-8000-00000000000c
A3_START=102400; A3_COUNT=81920
A4_START=184320; A4_COUNT=225280
C2_START=63488; C2_COUNT=65536

# sha256 of COUNT sectors at START of IMG.
region() { dd if="$1" bs=512 skip="$2" count="$3" status=none | sha256sum | cut -d' ' -f1; }

# Make an ext filesystem image of COUNT sectors and write it into IMG at START.
fs_into() { # img start count mkfs-args...
  local img="$1" start="$2" count="$3"; shift 3
  local t="$dir/mbrtest-part.img"
  rm -f "$t"; truncate -s $(( count * 512 )) "$t"
  "$@" "$t" >/dev/null
  dd if="$t" of="$img" bs=512 seek="$start" conv=notrunc status=none
  rm -f "$t"
}

case "$cmd" in
make)
  rm -f "$a" "$b" "$c"
  truncate -s 200M "$a"
  sfdisk -q "$a" <<'EOF'
label: dos
label-id: 0x4b454c4c
start=2048, size=65536, type=83, bootable
start=67584, size=34816, type=5
start=102400, size=81920, type=ef
start=184320, size=225280, type=7f
start=69632, size=32768, type=82
EOF
  # Boot code (GRUB's place): a recognisable pattern in bytes 0..439.
  head -c 440 /dev/zero | tr '\0' '\353' | dd of="$a" bs=1 conv=notrunc status=none
  root="$dir/mbrtest-debian"; rm -rf "$root"; mkdir -p "$root/etc" "$root/home/joel"
  echo "13.2" > "$root/etc/debian_version"
  echo "Debian's own file" > "$root/home/joel/keep.txt"
  fs_into "$a" 2048 65536 mke2fs -q -F -t ext4 -L Debian -d "$root"
  rm -rf "$root"
  t="$dir/mbrtest-swap.img"; rm -f "$t"; truncate -s $(( 32768 * 512 )) "$t"; chmod 600 "$t"; mkswap -L swap "$t" >/dev/null
  dd if="$t" of="$a" bs=512 seek=69632 conv=notrunc status=none; rm -f "$t"
  t="$dir/mbrtest-esp.img"; rm -f "$t"; truncate -s $(( 81920 * 512 )) "$t"; mkfs.fat -F 32 -n KELLOS "$t" >/dev/null
  dd if="$t" of="$a" bs=512 seek=102400 conv=notrunc status=none; rm -f "$t"
  fs_into "$a" "$A4_START" "$A4_COUNT" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -U "$UUID_A"

  truncate -s 96M "$b"
  sfdisk -q "$b" <<'EOF'
label: dos
start=2048, size=61440, type=83
start=63488, size=67584, type=7f
start=131072, size=61440, type=ef
EOF
  fs_into "$b" 2048 61440 mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -U "$UUID_B"
  fs_into "$b" 63488 67584 mkfs.ext3 -q -F -b 4096 -L NOT-KELLOS
  t="$dir/mbrtest-esp.img"; rm -f "$t"; truncate -s $(( 61440 * 512 )) "$t"; mkfs.fat -F 16 -n SYSTEM "$t" >/dev/null
  dd if="$t" of="$b" bs=512 seek=131072 conv=notrunc status=none; rm -f "$t"

  truncate -s 64M "$c"
  sfdisk -q "$c" <<'EOF'
label: gpt
first-lba: 2048
start=2048, size=61440, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="Linux"
start=63488, size=65536, type=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC, name="KELLOS-DATA"
EOF
  fs_into "$c" 2048 61440 mkfs.ext3 -q -F -b 4096 -L Linux
  fs_into "$c" "$C2_START" "$C2_COUNT" mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -U "$UUID_C"

  {
    echo "a_outside $(region "$a" 0 "$A3_START")"
    echo "b_all $(sha256sum < "$b" | cut -d' ' -f1)"
    echo "c_before $(region "$c" 0 "$C2_START")"
    echo "c_fs $(region "$c" $(( C2_START + 1 )) $(( C2_COUNT - 1 )))"
    echo "c_after $(region "$c" $(( C2_START + C2_COUNT )) $(( 131072 - C2_START - C2_COUNT )))"
  } > "$dir/test-mbr.sums"
  ;;
check)
  fail() { echo "mkmbrtest: $*" >&2; exit 1; }
  get() { grep "^$1 " "$dir/test-mbr.sums" | cut -d' ' -f2; }
  [ "$(region "$a" 0 "$A3_START")" = "$(get a_outside)" ] || fail "disk a changed outside its Kellos partitions (MBR, Debian or swap)"
  [ "$(sha256sum < "$b" | cut -d' ' -f1)" = "$(get b_all)" ] || fail "disk b (no Kellos partition) changed"
  [ "$(region "$c" 0 "$C2_START")" = "$(get c_before)" ] || fail "disk c changed before its KELLOS-DATA partition"
  [ "$(region "$c" $(( C2_START + C2_COUNT )) $(( 131072 - C2_START - C2_COUNT )))" = "$(get c_after)" ] || fail "disk c changed after its KELLOS-DATA partition (backup GPT)"
  [ "$(region "$c" $(( C2_START + 1 )) $(( C2_COUNT - 1 )))" = "$(get c_fs)" ] || fail "disk c's KELLOS-DATA filesystem changed (only its boot sector was to be)"
  dd if="$c" bs=512 skip="$C2_START" count=1 status=none | head -c 16 | grep -q 'kellos window c' || fail "the test's write into disk c's window is missing"
  t="$dir/mbrtest-check.img"
  dd if="$a" of="$t" bs=512 skip="$A4_START" count="$A4_COUNT" status=none
  head -c 16 "$t" | grep -q 'kellos window a' || fail "the test's write into disk a's window is missing"
  e2fsck -fn "$t" >/dev/null 2>&1 || { e2fsck -fn "$t" >&2 || true; fail "e2fsck found problems in disk a's data partition"; }
  for f in /README /.kellos-layout /root/mbr-note.txt /usr/local/bin/hello-mbr; do
    debugfs -R "stat $f" "$t" 2>/dev/null | grep -q '^Inode:' || fail "$f is not on disk a's data partition"
  done
  rm -f "$t"
  # The EFI partition: clean FAT, with what kellos-install-kernel left (k1 installed,
  # k2 as .prev after --rollback).
  t="$dir/mbrtest-check-esp.img"
  dd if="$a" of="$t" bs=512 skip="$A3_START" count="$A3_COUNT" status=none
  fsck.fat -n "$t" >/dev/null 2>&1 || { fsck.fat -n "$t" >&2 || true; fail "fsck.fat found problems in disk a's EFI partition"; }
  . "$(dirname "$0")/lib/kellos-esp.sh"; ROOT="$(cd "$(dirname "$0")/.." && pwd)"; kellos_mtools
  [ "$(mtype -i "$t" ::/kernel-x86_64)" = "$(printf '\177ELF kernel one')" ] || fail "/boot/kernel-x86_64 is not the rolled-back kernel"
  [ "$(mtype -i "$t" ::/kernel-x86_64.prev)" = "$(printf '\177ELF kernel two')" ] || fail "/boot/kernel-x86_64.prev is not the replaced kernel"
  rm -f "$t"
  echo "mkmbrtest: only Kellos's partitions changed; disk a's data and EFI partitions are clean and hold the files"
  ;;
*) echo "usage: $0 make|check DIR" >&2; exit 2 ;;
esac
