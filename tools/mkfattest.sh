#!/usr/bin/env bash
# target/test-fat.img: a GPT disk of FAT filesystems for tests/fat.rs, made by mkfs.fat
# and filled by mtools (tools/get-mtools.sh), as another OS would leave them. The test
# mounts them read-write: tools/runner.sh attaches a fresh copy every run, and checks
# each partition with `fsck.fat -n` and mtools afterwards (tools/fatcheck.sh).
#
#   part 1 "FAT12"   4 MiB, mkfs.fat -F 12
#   part 2 "FAT16"  32 MiB, mkfs.fat -F 16
#   part 3 "FAT32"  64 MiB, mkfs.fat -F 32 -s 1
#
# Each holds the same files:
#   hello.txt                      "hello from fat\n"
#   UPPER.TXT                      "upper\n" (a plain 8.3 name)
#   A long file name, with spaces.txt  "long\n"
#   café ünïcode.txt               "unicode\n"
#   readonly.txt                   "ro\n", read-only attribute
#   dir/sub/deep.txt               "deep\n"
#   many/file number NNN.txt       NNN = 000..199, "NNN\n" (a directory of many clusters)
#   big.bin                        300 KiB, byte i = (7 i + i / 4096) mod 256, in two
#                                  pieces (it fills a hole left by gap.bin first)
#   after.bin                      8 KiB of 'A' (what split big.bin)
#
#   tools/mkfattest.sh <output>
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin:$("$(dirname "$0")/get-mtools.sh")"
export MTOOLS_SKIP_CHECK=1 LC_ALL=C.UTF-8
out="$1"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

r="$tmp/files"; mkdir -p "$r/dir/sub" "$r/many"
printf 'hello from fat\n' > "$r/hello.txt"
printf 'upper\n' > "$r/UPPER.TXT"
printf 'long\n' > "$r/A long file name, with spaces.txt"
printf 'unicode\n' > "$r/café ünïcode.txt"
printf 'ro\n' > "$r/readonly.txt"
printf 'deep\n' > "$r/dir/sub/deep.txt"
for i in $(seq -w 0 199); do printf '%s\n' "$i" > "$r/many/file number $i.txt"; done
python3 - "$r" <<'PY'
import sys
r = sys.argv[1]
open(f"{r}/big.bin", "wb").write(bytes(((i * 7) + (i >> 12)) & 0xff for i in range(300 << 10)))
open(f"{r}/gap.bin", "wb").write(b"G" * (64 << 10))
open(f"{r}/after.bin", "wb").write(b"A" * (8 << 10))
PY

mkpart() { # <image> <size MiB> <mkfs.fat args...>
  local img="$1" size="$2"; shift 2
  truncate -s "${size}M" "$img"
  mkfs.fat "$@" "$img" >/dev/null
  local m=(-i "$img")
  mcopy "${m[@]}" "$r/hello.txt" "$r/UPPER.TXT" "$r/A long file name, with spaces.txt" "$r/café ünïcode.txt" "$r/readonly.txt" ::/
  mattrib "${m[@]}" +r ::/readonly.txt
  mmd "${m[@]}" ::/dir ::/dir/sub ::/many
  mcopy "${m[@]}" "$r/dir/sub/deep.txt" ::/dir/sub/
  mcopy "${m[@]}" "$r"/many/* ::/many/
  # gap.bin, then after.bin behind it; deleting gap.bin leaves a 64 KiB hole that
  # big.bin fills before going on past after.bin.
  mcopy "${m[@]}" "$r/gap.bin" "$r/after.bin" ::/
  mdel "${m[@]}" ::/gap.bin
  mcopy "${m[@]}" "$r/big.bin" ::/
  fsck.fat -n "$img" >/dev/null
}
mkpart "$tmp/p1.img" 4 -F 12 -n FAT12TEST
mkpart "$tmp/p2.img" 32 -F 16 -n FAT16TEST
mkpart "$tmp/p3.img" 64 -F 32 -s 1 -n FAT32TEST

img="$tmp/fat.img"
truncate -s 104M "$img"
sfdisk -q "$img" <<'GPT'
label: gpt
first-lba: 2048
start=2048,   size=8192,   type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="FAT12"
start=10240,  size=65536,  type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="FAT16"
start=75776,  size=131072, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7, name="FAT32"
GPT
starts=(2048 10240 75776)
for p in 1 2 3; do
  dd if="$tmp/p$p.img" of="$img" bs=512 seek="${starts[$((p - 1))]}" conv=notrunc status=none
done
mv "$img" "$out"
