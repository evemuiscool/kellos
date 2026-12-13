#!/usr/bin/env bash
# Build the Kellos C library: musl 1.2.5 plus tools/kellos-libc/musl-1.2.5-kellos.patch.
#
#   tools/build-kellos-libc.sh [prefix]          (default prefix: third_party/kellos-libc)
#
# The fork (see the patch; docs/abi.md) differs from musl only where Kellos needs it:
#   - crt1.o, Scrt1.o, rcrt1.o and libc.so carry the Kellos ABI note, so every program
#     linked against this libc runs with the Kellos system call personality;
#   - system call numbers come from the Kellos syscall table, src/abi/kellos.tbl (also
#     the kernel's), via tools/kellos-libc/gen-syscalls.py -> arch/x86_64/bits/syscall.h.in,
#     in C and in the few assembly files that used literal numbers;
#   - its dynamic linker is /lib/ld-kellos-x86_64.so.1, with search path file
#     /etc/ld-kellos-x86_64.path, beside musl's own /lib/ld-musl-x86_64.so.1;
#   - the gcc wrapper is kellos-gcc (kellos-gcc.specs).
#
# Result in <prefix>: bin/kellos-gcc, include/, lib/{libc.a,libc.so,crt1.o,Scrt1.o,
# rcrt1.o,crti.o,crtn.o,...}, syslib/ld-kellos-x86_64.so.1 (-> libc.so; install it as
# /lib/ld-kellos-x86_64.so.1). Rebuilt only when the patch, the syscall table or this
# script change.
#
# Environment: CC (default gcc) and CROSS_COMPILE (prefix of ar/ranlib), e.g. to build
# it with the musl-cross-make compiler for the Rust toolchain's sysroot; CFLAGS.
set -euo pipefail
MUSL=musl-1.2.5
MUSL_SHA=a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
prefix=$(mkdir -p "${1:-$tp/kellos-libc}" && cd "${1:-$tp/kellos-libc}" && pwd)
patch_file=$root/tools/kellos-libc/$MUSL-kellos.patch
tbl=$root/src/abi/kellos.tbl
gen=$root/tools/kellos-libc/gen-syscalls.py

stamp="$(cat "$patch_file" "$tbl" "$gen" "$0" | sha256sum | cut -c1-16) ${CC:-gcc} ${CFLAGS:-}"
if [ -f "$prefix/lib/libc.so" ] && [ "$(cat "$prefix/.kellos-libc-stamp" 2>/dev/null)" = "$stamp" ]; then
    exit 0
fi

mkdir -p "$tp/dl"
tarball=$tp/dl/$MUSL.tar.gz
[ -f "$tarball" ] || curl -fsSL -o "$tarball" "https://musl.libc.org/releases/$MUSL.tar.gz"
echo "$MUSL_SHA  $tarball" | sha256sum -c --quiet

b=$prefix/.build
rm -rf "$b" && mkdir -p "$b" && cd "$b"
tar xf "$tarball" --strip-components=1
patch -p1 --quiet < "$patch_file"
python3 -I "$gen" "$tbl" arch/x86_64/bits/syscall.h.in > syscall.h.in.kellos
mv syscall.h.in.kellos arch/x86_64/bits/syscall.h.in
./configure --prefix="$prefix" --syslibdir=/lib --enable-shared --enable-wrapper=gcc \
    ${CROSS_COMPILE:+CROSS_COMPILE="$CROSS_COMPILE"} >/dev/null
make -j"${JOBS:-$(nproc)}" >/dev/null
rm -rf "$prefix"/{bin,include,lib,syslib}
make install DESTDIR= syslibdir="$prefix/syslib" >/dev/null
cd "$prefix" && rm -rf "$b"
echo "$stamp" > "$prefix/.kellos-libc-stamp"
echo "build-kellos-libc: $prefix"
