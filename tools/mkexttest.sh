#!/usr/bin/env bash
# target/test-ext.img: a GPT disk of ext3/ext4 filesystems for tests/ext4_ro.rs (read
# only; the test attaches it with snapshot=on). Made by e2fsprogs from directories built
# here; file contents are patterns the test recomputes.
#
#   part 1 "EXT4"    48 MiB, mkfs.ext4 defaults (4 KiB blocks, extents, 64bit, flex_bg,
#                    metadata_csum, huge_file...): extent trees of depth 0, 1 and 2, a
#                    5 GiB sparse file, an unwritten extent over non-zero blocks, an
#                    htree directory of 3000 files, symlinks, hard link, ns timestamps,
#                    bin/hello (user/bin/hello: exec from ext4)
#   part 2 "INLINE"   8 MiB, ext4 with inline_data: inline files, directory, symlink
#   part 3 "EXT3"    16 MiB, mkfs.ext3 (1 KiB blocks, block maps up to triple indirect)
#   part 4 "JOURNAL" 16 MiB, ext4 (1 KiB blocks) needing recovery: three committed
#                    transactions (one revokes a block of the first; one escapes a block
#                    starting with the jbd2 magic) and an uncommitted one after them
#   part 5 "METABG"  32 MiB, ext4 with meta_bg, 1 KiB blocks, 1024 blocks per group: the
#                    second descriptor block lives in group 16; d<0..39>/f<0..29>
#
#   tools/mkexttest.sh <output>
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
out="$1"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
q() { "$@" >/dev/null 2>&1; }
bmap() { debugfs -R "bmap $2 $3" "$1" 2>/dev/null; }
ts="2024-02-29 12:34:56.123456789 UTC"

# ---- part 1: ext4 ----
r="$tmp/r1"; mkdir -p "$r/dir/sub" "$r/many"
echo "hello from ext4" > "$r/hello.txt"
python3 - "$r" <<'PY'
import os, sys
r = sys.argv[1]
# big.bin: 3 MiB, byte i = (7 i + i / 4096) mod 256: one contiguous extent.
with open(f"{r}/big.bin", "wb") as f:
    f.write(bytes(((i * 7) + (i >> 12)) & 0xff for i in range(3 << 20)))
# sparse.bin: 5000 bytes at k MiB (k < 12), byte j = (7k + j) mod 256, and 4096 bytes of
# 0xAB at 5 GiB: 13 extents (a depth-1 tree), size past 4 GiB.
with open(f"{r}/sparse.bin", "wb") as f:
    for k in range(12):
        f.seek(k << 20); f.write(bytes((k * 7 + j) & 0xff for j in range(5000)))
    f.seek(5 << 30); f.write(b"\xab" * 4096)
# deep.bin: block 2k (k < 1500) holds the u32 k repeated: 1500 extents, a depth-2 tree.
with open(f"{r}/deep.bin", "wb") as f:
    for k in range(1500):
        f.seek(k * 8192); f.write(k.to_bytes(4, "little") * 1024)
# prealloc.bin: 64 KiB of 'X', turned into an unwritten extent below (reads as zeros).
with open(f"{r}/prealloc.bin", "wb") as f: f.write(b"X" * 65536)
for i in range(3000):
    with open(f"{r}/many/f{i:04}", "w") as f: f.write(f"file {i}\n")
with open(f"{r}/dir/sub/deep.txt", "w") as f: f.write("in a subdirectory\n")
PY
hello_bin="$(cd "$(dirname "$0")/.." && pwd)/user/bin/hello"
[ -x "$hello_bin" ] || { echo "mkexttest: $hello_bin not built yet (cargo build first)" >&2; exit 1; }
mkdir -p "$r/bin"; cp "$hello_bin" "$r/bin/hello"
ln -s hello.txt "$r/link"
ln -s "dir/sub/../sub/../../dir/sub/../../dir/sub/deep.txt-and-then-some/../deep.txt" "$r/longlink"
ln "$r/hello.txt" "$r/hard.txt"
touch -d "$ts" "$r/hello.txt"
truncate -s 48M "$tmp/p1.img"
mkfs.ext4 -q -F -b 4096 -L ext4-part -d "$r" "$tmp/p1.img"
# Mark prealloc.bin's (only) extent unwritten: ee_len is the low half of i_block[4].
ino=prealloc.bin
ext=$(debugfs -R "ex $ino" "$tmp/p1.img" 2>/dev/null | awk 'NR>1')
[ "$(echo "$ext" | wc -l)" = 1 ] || { echo "mkexttest: prealloc.bin is not one extent" >&2; exit 1; }
len=$(echo "$ext" | awk '{print $NF}')
q debugfs -w -R "sif $ino block[4] $(( len + 32768 ))" "$tmp/p1.img"
debugfs -R "ex $ino" "$tmp/p1.img" 2>/dev/null | grep -q Uninit || { echo "mkexttest: unwritten extent not made" >&2; exit 1; }
# hello.txt: mtime 2024-02-29 12:34:56.123456789, atime the same second plus 2^32 (epoch
# bits: year 2160). mke2fs -d keeps whole seconds only.
q debugfs -w -R "sif hello.txt mtime_extra $(( 123456789 << 2 ))" "$tmp/p1.img"
q debugfs -w -R "sif hello.txt atime_extra 1" "$tmp/p1.img"

# ---- part 2: ext4 with inline data ----
r="$tmp/r2"; mkdir -p "$r/idir"
printf 'tiny inline file\n' > "$r/tiny.txt"                                  # in i_block
python3 -c "print('x' * 99, end='')" > "$r/small.txt"; echo >> "$r/small.txt" # + xattr
echo one > "$r/idir/a"; echo two > "$r/idir/b"; echo three > "$r/idir/c"
ln -s "idir/../idir/../tiny.txt" "$r/ilink"
truncate -s 8M "$tmp/p2.img"
mkfs.ext4 -q -F -L inline-part -I 256 -O inline_data -d "$r" "$tmp/p2.img"
for f in tiny.txt small.txt idir; do
  debugfs -R "stat $f" "$tmp/p2.img" 2>/dev/null | grep -q "Size of inline data" \
    || { echo "mkexttest: $f is not inline" >&2; exit 1; }
done

# ---- part 3: ext3 ----
r="$tmp/r3"; mkdir -p "$r"
python3 - "$r" <<'PY'
import sys
r = sys.argv[1]
# 1 MiB through the double-indirect block (1 KiB blocks: 12 direct, 256 single).
with open(f"{r}/blockmap.bin", "wb") as f:
    f.write(bytes(((i * 13) + (i >> 10)) & 0xff for i in range(1 << 20)))
# 1000 bytes of 0x5A at 80 MiB: triple indirect.
with open(f"{r}/triple.bin", "wb") as f:
    f.seek(80 << 20); f.write(b"\x5a" * 1000)
PY
echo "hello from ext3" > "$r/hello.txt"
truncate -s 16M "$tmp/p3.img"
mkfs.ext3 -q -F -L ext3-part -b 1024 -d "$r" "$tmp/p3.img"

# ---- part 4: ext4 with a journal to replay ----
r="$tmp/r4"; mkdir -p "$r/jdir"
echo hi > "$r/a.txt"; echo original-b > "$r/b.txt"; echo original-c > "$r/c.txt"; echo x > "$r/jdir/old.txt"
j="$tmp/p4.img"
truncate -s 16M "$j"
mkfs.ext4 -q -F -L journal-part -b 1024 -d "$r" "$j"
A=$(bmap "$j" a.txt 0); B=$(bmap "$j" b.txt 0); C=$(bmap "$j" c.txt 0); D=$(bmap "$j" jdir 0)
blk() { dd if="$j" bs=1024 skip="$1" count=1 status=none; }
blk "$A" > "$tmp/ba"; printf 'JOURNALED!\n' | dd of="$tmp/ba" conv=notrunc status=none
blk "$B" > "$tmp/bb"; printf 'REVOKED!!!\n' | dd of="$tmp/bb" conv=notrunc status=none
blk "$C" > "$tmp/bc"; printf '\xc0\x3b\x39\x98escaped\n' | dd of="$tmp/bc" conv=notrunc status=none
blk "$D" > "$tmp/bd"
python3 - "$tmp/bd" <<'PY'
import sys
p = sys.argv[1]; d = open(p, "rb").read(); i = d.find(b"old.txt"); assert i > 0
open(p, "wb").write(d[:i] + b"new.txt" + d[i + 7:])
PY
cat "$tmp/ba" "$tmp/bb" > "$tmp/t1"; cat "$tmp/bc" "$tmp/bd" > "$tmp/t3"
q debugfs -w -f - "$j" <<EOF
jo -c
jw -b $A,$B $tmp/t1
jw -r $B
jw -b $C,$D $tmp/t3
jc
EOF
# The log now ends at journal block 11: add transaction 4 there with no commit block.
J11=$(bmap "$j" "<8>" 11); J12=$(bmap "$j" "<8>" 12)
python3 - "$j" "$J11" "$J12" "$A" <<'PY'
import struct, sys
img, j11, j12, a = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
with open(img, "r+b") as f:
    f.seek(j11 * 1024); assert f.read(4) != b"\xc0\x3b\x39\x98", "journal block 11 in use"
    desc = struct.pack(">III", 0xC03B3998, 1, 4) + struct.pack(">IIII", a, 0x8 | 0x2, 0, 0)
    f.seek(j11 * 1024); f.write(desc.ljust(1024, b"\0"))
    f.seek(j12 * 1024); f.write(b"UNCOMMITTED\n".ljust(1024, b"\0"))
PY
debugfs -R "logdump" "$j" 2>/dev/null | grep -q "sequence 3, type 2 (commit block)" || { echo "mkexttest: journal not written" >&2; exit 1; }
dumpe2fs -h "$j" 2>/dev/null | grep -q needs_recovery || { echo "mkexttest: no needs_recovery" >&2; exit 1; }

# ---- part 5: meta_bg ----
r="$tmp/r5"; mkdir -p "$r"
# 40 directories of 30 files: 1240 inodes, 64 per group, so groups 16-19 are used too.
for d in $(seq 0 39); do mkdir "$r/d$d"; for f in $(seq 0 29); do echo "d$d f$f" > "$r/d$d/f$f"; done; done
truncate -s 32M "$tmp/p5.img"
mkfs.ext4 -q -F -L metabg-part -b 1024 -g 1024 -N 2048 -O meta_bg,^resize_inode -d "$r" "$tmp/p5.img"
dumpe2fs -h "$tmp/p5.img" 2>/dev/null | grep -q meta_bg || { echo "mkexttest: no meta_bg" >&2; exit 1; }

# ---- the GPT disk ----
img="$tmp/ext.img"
truncate -s 130M "$img"
sfdisk -q "$img" <<'GPT'
label: gpt
first-lba: 2048
start=2048,   size=98304, name="EXT4"
start=100352, size=16384, name="INLINE"
start=116736, size=32768, name="EXT3"
start=149504, size=32768, name="JOURNAL"
start=182272, size=65536, name="METABG"
GPT
starts=(2048 100352 116736 149504 182272)
for p in 1 2 3 4 5; do
  dd if="$tmp/p$p.img" of="$img" bs=512 seek="${starts[$((p - 1))]}" conv=notrunc status=none
done
mv "$img" "$out"
