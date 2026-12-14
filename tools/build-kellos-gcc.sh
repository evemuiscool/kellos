#!/usr/bin/env bash
# Build GCC and binutils that run ON Kellos (native: host = target = x86_64 musl),
# for building Kellos on Kellos (the kernel's C in csrc/, user/build.sh's programs).
#
#   tools/build-kellos-gcc.sh <work-dir> [jobs]
#
# <work-dir> is tools/build-kellos-toolchain.sh's: it needs musl-cross-make (with its
# source tarballs) and cross-kellos, the cross compiler using the Kellos C library.
# musl-cross-make builds GCC 14.2.0 (C, C++) and binutils 2.44 with NATIVE=1, compiled
# by cross-kellos and linked statically: every program is a branded Kellos executable
# (the Kellos libc's start files carry the ABI note) with no shared libraries to find.
# The compilers' sysroot (/) gets the Kellos libc's headers, libraries and start files,
# like cross-kellos, so what they link is Kellos's too.
#
# Result: <work-dir>/native-gcc (bin/gcc, bin/as, bin/ld, bin/ar, ...; install it as
# /disk/gcc, tools/install-kellos-toolchain.sh does). Skipped when already built.
set -euo pipefail
W=$(cd "$1" && pwd)
jobs=${2:-8}
kc=$W/cross-kellos
out=$W/native-gcc
[ -x "$kc/bin/x86_64-linux-musl-gcc" ] || { echo "no $kc (run tools/build-kellos-toolchain.sh)" >&2; exit 1; }
[ -x "$out/bin/gcc" ] && [ -f "$out/.kellos-libc-stamp" ] && cmp -s "$out/.kellos-libc-stamp" "$kc/.kellos-libc-stamp" && exit 0
run() { nice -n 19 ionice -c3 "$@"; }

# Its own copy of musl-cross-make (config.mak is per tree), sharing the source tarballs.
m=$W/musl-cross-make-native
if [ ! -f "$m/Makefile" ]; then
    mkdir -p "$m"
    (cd "$W/musl-cross-make" && cp -a Makefile litecross patches hashes cowpatch.sh "$m/" && cp -a sources "$m/")
fi
cat > "$m/config.mak" <<EOF
TARGET = x86_64-linux-musl
NATIVE = 1
OUTPUT = $out.tmp
GCC_VER = 14.2.0
MUSL_VER = 1.2.5
BINUTILS_VER = 2.44
COMMON_CONFIG += CC="x86_64-linux-musl-gcc -static --static" CXX="x86_64-linux-musl-g++ -static --static"
COMMON_CONFIG += CFLAGS="-g0 -O2" CXXFLAGS="-g0 -O2" LDFLAGS="-s -static"
GCC_CONFIG += --enable-languages=c,c++ --disable-multilib --enable-default-pie --disable-lto --disable-plugin
EOF
rm -rf "$out.tmp"
PATH=$kc/bin:$PATH run make -C "$m" -j"$jobs" install

# Sysroot: the Kellos libc instead of the musl musl-cross-make built (as cross-kellos).
cp -a "$kc/x86_64-linux-musl/include/." "$out.tmp/include/"
cp -a "$kc"/x86_64-linux-musl/lib/*.[ao] "$kc/x86_64-linux-musl/lib/libc.so" "$out.tmp/lib/"
rm -f "$out.tmp/lib/ld-musl-x86_64.so.1"
ln -sf libc.so "$out.tmp/lib/ld-kellos-x86_64.so.1"
spec=$(dirname "$("$kc/bin/x86_64-linux-musl-gcc" -print-libgcc-file-name)")/specs
rel=${spec#"$kc"/}
mkdir -p "$out.tmp/$(dirname "$rel")"
# ... with the LTO linker plugin only on request (-fuse-linker-plugin): ld is static and
# cannot load plugins, and gcc would otherwise pass one to every link.
sed 's/%{!fno-use-linker-plugin:%{!fno-lto:/%{fuse-linker-plugin:%{!fno-lto:/' "$spec" > "$out.tmp/$rel"
grep -q '%{fuse-linker-plugin:%{!fno-lto:' "$out.tmp/$rel" || { echo "build-kellos-gcc: linker plugin spec not found" >&2; exit 1; }
cp "$kc/.kellos-libc-stamp" "$out.tmp/"
rm -rf "$out" && mv "$out.tmp" "$out"
file "$out/bin/gcc"
echo "build-kellos-gcc: $out"
