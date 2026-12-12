#!/usr/bin/env bash
# After tests/fat.rs: every partition of target/test-fat.img must pass `fsck.fat -n`
# (which also fails on the dirty bit, so each must have been unmounted cleanly), and
# the files the test wrote must read back with mtools as the test left them.
#   tools/fatcheck.sh <image>
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin:$("$(dirname "$0")/get-mtools.sh")"
export MTOOLS_SKIP_CHECK=1 LC_ALL=C.UTF-8
img="$1"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "fatcheck: $kind: $*" >&2; exit 1; }
for p in "FAT12 2048 8192" "FAT16 10240 65536" "FAT32 75776 131072"; do
  set -- $p; kind=$1
  dd if="$img" of="$tmp/p.img" bs=512 skip="$2" count="$3" status=none
  echo "fatcheck: $kind: fsck.fat -n"
  fsck.fat -n "$tmp/p.img" || fail "fsck.fat found problems"
  m=(-i "$tmp/p.img")
  [ "$(mtype "${m[@]}" "::/Written by rust-os.txt")" = "written on rust-os $kind" ] || fail "Written by rust-os.txt"
  mdir -b "${m[@]}" ::/ | grep -qx '::/HeLLo.TXT' || fail "no HeLLo.TXT: $(mdir -b "${m[@]}" ::/)"
  [ "$(mdir -b "${m[@]}" "::/new dir" | wc -l)" = 60 ] || fail "new dir does not hold 60 files"
  [ "$(mdir -b "${m[@]}" ::/many | wc -l)" = 100 ] || fail "many/ does not hold 100 files"
  [ "$(mtype "${m[@]}" "::/dir/sub/moved upper.txt")" = upper ] || fail "moved upper.txt"
  mcopy -n "${m[@]}" ::/new.bin ::/big.bin ::/grown.txt "$tmp/"
  python3 - "$tmp" <<'PY' || fail "file contents"
import sys
t = sys.argv[1]
nb = open(f"{t}/new.bin", "rb").read()
assert nb == bytes((i * 13 + 5 + (i >> 9)) & 0xff for i in range(200 * 1024)), "new.bin"
b = open(f"{t}/big.bin", "rb").read()
assert b == bytes(((i * 7) + (i >> 12)) & 0xff for i in range(100000)), "big.bin"
g = open(f"{t}/grown.txt", "rb").read()
assert g == b"abc" + bytes(9997) + b"xyz", "grown.txt"
PY
  if [ "$kind" = FAT32 ]; then
    mcopy -n "${m[@]}" ::/bbdir/copy.bin "$tmp/copy.bin"
    cmp -s "$tmp/copy.bin" "$tmp/new.bin" || fail "bbdir/copy.bin"
    [ "$(mtype "${m[@]}" ::/bbdir/BB.TXT)" = "from busybox" ] || fail "bbdir/BB.TXT"
  fi
  rm -f "$tmp"/*.bin "$tmp"/*.txt
  echo "fatcheck: $kind: ok"
done
