#!/usr/bin/env bash
# Static disk tools for Kellos (musl), for the installer and for maintaining disks:
#   tools/build-disktools.sh   -> user/prebuilt/disktools/usr/sbin/ (embedded in the
#                                 kernel image like dynroot, so every Kellos has them)
#     e2fsprogs  e2fsck (fsck.ext2/3/4), resize2fs, mke2fs (mkfs.ext2/3/4), tune2fs,
#                debugfs, dumpe2fs, e2label, e2image
#     dosfstools mkfs.fat (mkfs.vfat), fsck.fat
#     util-linux sfdisk, blkid
#     kellos-blk  unlock a disk for the installer, re-read a partition table
# Needs tools/build-busybox.sh's musl (third_party/musl). Sources go into third_party/.
set -euo pipefail
E2=e2fsprogs-1.47.2
DOS=dosfstools-4.2
UL=util-linux-2.40.4
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
out=$root/user/prebuilt/disktools/usr/sbin
CC="$tp/musl/bin/musl-gcc"
[ -x "$CC" ] || { echo "build-disktools: run tools/build-busybox.sh first (it builds musl)" >&2; exit 1; }
kh=$tp/kernel-headers
LDFLAGS="-static -Wl,-Ttext-segment=0x40400000 -Wl,-z,noexecstack"
CFLAGS="-O2 -I$kh"
jobs=$(nproc)
mkdir -p "$tp/dl" "$out"
cd "$tp/dl"
[ -f $E2.tar.xz ] || curl -fsSLO https://mirrors.edge.kernel.org/pub/linux/kernel/people/tytso/e2fsprogs/v1.47.2/$E2.tar.xz
[ -f $DOS.tar.gz ] || curl -fsSLO https://github.com/dosfstools/dosfstools/releases/download/v4.2/$DOS.tar.gz
[ -f $UL.tar.xz ] || curl -fsSLO https://mirrors.edge.kernel.org/pub/linux/utils/util-linux/v2.40/$UL.tar.xz

fresh() { rm -rf "$tp/build-$1" && mkdir -p "$tp/build-$1" && cd "$tp/build-$1" && tar xf "$tp/dl/$2" --strip-components=1; }
fail() { echo "build-disktools: $1 failed; the end of $2:" >&2; tail -30 "$2" >&2; exit 1; }

# e2fsprogs
if [ ! -x "$out/resize2fs" ]; then
  fresh e2fsprogs $E2.tar.xz
  CC="$CC" CFLAGS="$CFLAGS" LDFLAGS="$LDFLAGS" ./configure --host=x86_64-linux-musl \
      --disable-nls --disable-fuse2fs --disable-defrag --disable-uuidd \
      --disable-e2initrd-helper --disable-tdb --disable-backtrace --disable-shared \
      --enable-static --with-crond-dir=no --with-systemd-unit-dir=no --with-udev-rules-dir=no \
      >configure.log 2>&1 || fail "e2fsprogs configure" configure.log
  make -j"$jobs" >make.log 2>&1 || fail "e2fsprogs make" make.log
  cp e2fsck/e2fsck resize/resize2fs misc/mke2fs misc/tune2fs debugfs/debugfs misc/dumpe2fs misc/e2image "$out/"
  # mke2fs picks the feature set from mke2fs.conf; without one it uses its built-in
  # defaults, which are fine (the installer passes -t ext3 and options).
  for n in fsck.ext2 fsck.ext3 fsck.ext4; do ln -sf e2fsck "$out/$n"; done
  for n in mkfs.ext2 mkfs.ext3 mkfs.ext4; do ln -sf mke2fs "$out/$n"; done
  ln -sf tune2fs "$out/e2label"
fi

# dosfstools
if [ ! -x "$out/mkfs.fat" ]; then
  fresh dosfstools $DOS.tar.gz
  CC="$CC" CFLAGS="$CFLAGS" LDFLAGS="$LDFLAGS" ./configure --host=x86_64-linux-musl --without-udev \
      >configure.log 2>&1 || fail "dosfstools configure" configure.log
  make -j"$jobs" >make.log 2>&1 || fail "dosfstools make" make.log
  cp src/mkfs.fat src/fsck.fat "$out/"
  ln -sf mkfs.fat "$out/mkfs.vfat"; ln -sf fsck.fat "$out/fsck.vfat"
fi

# util-linux: only sfdisk and blkid (and the libraries they need), static.
if [ ! -x "$out/sfdisk" ]; then
  fresh util-linux $UL.tar.xz
  CC="$CC" CFLAGS="$CFLAGS" LDFLAGS="$LDFLAGS" ./configure --host=x86_64-linux-musl \
      --disable-all-programs --enable-fdisks=check --enable-blkid --enable-static-programs=sfdisk,blkid --enable-libfdisk --enable-libblkid \
      --enable-libuuid --enable-libsmartcols --disable-shared --enable-static --disable-nls \
      --without-ncurses --without-ncursesw --without-tinfo --without-readline --without-systemd \
      --without-udev --without-python --without-cap-ng --without-libmagic --without-btrfs \
      --disable-bash-completion --disable-asciidoc --disable-poman --disable-liblastlog2 \
      >configure.log 2>&1 || fail "util-linux configure" configure.log
  make -j"$jobs" sfdisk.static blkid.static >make.log 2>&1 || fail "util-linux make" make.log
  for p in sfdisk blkid; do cp "$p.static" "$out/$p"; done
fi

# Kellos's own: unlock a disk for the installer, re-read a partition table.
"$CC" $CFLAGS $LDFLAGS -o "$out/kellos-blk" "$root/tools/disktools/kellos-blk.c"

strip "$out"/* 2>/dev/null || true
for f in "$out"/*; do
  [ -L "$f" ] && continue
  file "$f" | grep -q "statically linked" || { echo "build-disktools: $f is not static" >&2; exit 1; }
done
ls -la "$out"
