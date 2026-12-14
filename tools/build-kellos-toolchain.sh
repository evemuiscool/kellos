#!/usr/bin/env bash
# Build the native Rust toolchain for Kellos: rustc, cargo, rustfmt and rust-lld that
# run ON Kellos and compile FOR it, target x86_64-unknown-kellos (target_os = "kellos",
# musl ABI, linked by rust-lld with no C toolchain needed on Kellos).
#
#   tools/build-kellos-toolchain.sh <work-dir> [jobs]      (needs ~60 GB in <work-dir>)
#
# Steps (each skipped when already done, so it can be re-run after a failure):
#   1. Rust 1.95.0 source tarball (checked against its published SHA-256)
#   2. a musl GCC cross compiler (musl-cross-make): C/C++ compiler for LLVM on Kellos,
#      then a copy of it using the Kellos C library (tools/build-kellos-libc.sh)
#   3. CMake (Kitware's release binary; LLVM needs it)
#   4. tools/kellos-toolchain/rewrite-cfgs.py: target_os = "kellos" gets the Linux code
#      in the compiler, the tools and the vendored crates (with explicit exceptions:
#      rustix on its libc backend, ...), but not in library/ or the libc crates
#   5. tools/kellos-toolchain/rust-1.95.0-kellos.patch (on top of that; regenerate it with
#      make-patch.sh): the x86_64-unknown-kellos target, `kellos` as an OS in LLVM's
#      Triple, bootstrap support, the standard library ported with explicit cfgs and
#      std::os::kellos (port-std.py; std-kellos-cfgs.md lists every site), the libc
#      crates' src/unix/kellos (port-libc.py)
#   6. x.py dist: LLVM + stage 1 rustc for this machine, then LLVM, rustc, cargo, rustfmt,
#      rust-lld cross-compiled for Kellos, and std for Kellos
#
# The result is <work-dir>/build/dist/{rustc,rust-std,cargo,rustfmt}-*-x86_64-unknown-kellos.tar.xz,
# rust-std-*-x86_64-unknown-none.tar.xz and rust-src-*.tar.xz (for -Zbuild-std: the
# kernel builds on Kellos with them);
# tools/install-kellos-toolchain.sh puts them on a disk image.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
W=$(mkdir -p "$1" && cd "$1" && pwd)
jobs=${2:-8}
RUST_VER=1.95.0
RUST_SHA=62b67230754da642a264ca0cb9fc08820c54e2ed7b3baba0289876d4cdb48c08
CMAKE_VER=3.31.6
src=$W/rustc-$RUST_VER-src
cd "$W"
run() { nice -n 19 ionice -c3 "$@"; }

# 1. Rust source
if [ ! -d "$src" ]; then
    until echo "$RUST_SHA  rustc-$RUST_VER-src.tar.xz" | sha256sum -c --quiet 2>/dev/null; do
        curl -fL -C - --retry 5 -O "https://static.rust-lang.org/dist/rustc-$RUST_VER-src.tar.xz" || sleep 5
    done
    tar xf "rustc-$RUST_VER-src.tar.xz"
fi

# 2. musl cross compiler (x86_64-linux-musl-gcc/g++, musl 1.2.5 like Kellos's own)
if [ ! -x "$W/cross/bin/x86_64-linux-musl-g++" ]; then
    [ -d musl-cross-make ] || git clone -q https://github.com/richfelker/musl-cross-make.git
    cat > musl-cross-make/config.mak <<EOF
TARGET = x86_64-linux-musl
OUTPUT = $W/cross
GCC_VER = 14.2.0
MUSL_VER = 1.2.5
BINUTILS_VER = 2.44
COMMON_CONFIG += CFLAGS="-g0 -O2" CXXFLAGS="-g0 -O2" LDFLAGS="-s"
GCC_CONFIG += --enable-languages=c,c++ --disable-multilib --enable-default-pie
EOF
    run make -C musl-cross-make -j"$jobs" install
fi

# 2b. The Kellos C library (tools/build-kellos-libc.sh) in a copy of that compiler,
#     cross-kellos, whose sysroot it replaces musl in, and whose gcc names its dynamic
#     linker (a specs file): C and C++ code built for Kellos (LLVM, rust-lld, rustc's C
#     parts and every Rust executable linked through it) links against the Kellos libc,
#     gets its branded start files and the interpreter /lib/ld-kellos-x86_64.so.1. The
#     same libc.a, libc.so and crt*.o ship as the Rust target's self-contained objects
#     (musl-root in bootstrap.toml). GCC's own libraries (libgcc_s, libstdc++) stay as
#     built against musl 1.2.5: the Kellos libc has the same C ABI.
kc=$W/cross-kellos
CC="$W/cross/bin/x86_64-linux-musl-gcc" CROSS_COMPILE="$W/cross/bin/x86_64-linux-musl-" JOBS=$jobs \
    run bash "$here/build-kellos-libc.sh" "$W/kellos-libc"
if ! cmp -s "$W/kellos-libc/.kellos-libc-stamp" "$kc/.kellos-libc-stamp"; then
    rm -rf "$kc.tmp" && cp -a "$W/cross" "$kc.tmp"
    sr=$kc.tmp/x86_64-linux-musl
    cp -a "$W/kellos-libc/include/." "$sr/include/"
    cp -a "$W"/kellos-libc/lib/*.[ao] "$W/kellos-libc/lib/libc.so" "$sr/lib/"
    rm -f "$sr/lib/ld-musl-x86_64.so.1"
    ln -s libc.so "$sr/lib/ld-kellos-x86_64.so.1"
    kgcc=$kc.tmp/bin/x86_64-linux-musl-gcc
    "$kgcc" -dumpspecs | sed 's|/lib/ld-musl-x86_64\.so\.1|/lib/ld-kellos-x86_64.so.1|g' \
        > "$(dirname "$("$kgcc" -print-libgcc-file-name)")/specs"
    cp "$W/kellos-libc/.kellos-libc-stamp" "$kc.tmp/"
    rm -rf "$kc" && mv "$kc.tmp" "$kc"
fi

# 3. CMake
if [ ! -x "$W/cmake/bin/cmake" ]; then
    t=cmake-$CMAKE_VER-linux-x86_64
    curl -fsSLO "https://github.com/Kitware/CMake/releases/download/v$CMAKE_VER/$t.tar.gz"
    curl -fsSL "https://github.com/Kitware/CMake/releases/download/v$CMAKE_VER/cmake-$CMAKE_VER-SHA-256.txt" | grep " $t.tar.gz" | sha256sum -c
    tar xzf "$t.tar.gz" && ln -sfn "$t" cmake
fi

# 4 + 5. Patch the source (once)
if [ ! -f "$src/.kellos-patched" ]; then
    python3 -I "$here/kellos-toolchain/rewrite-cfgs.py" "$src"
    patch -d "$src" -p1 --forward < "$here/kellos-toolchain/rust-$RUST_VER-kellos.patch"
    python3 -I "$here/kellos-toolchain/fix-checksums.py" "$src"
    touch "$src/.kellos-patched"
fi
sed "s|@WORK@|$W|g; s|@JOBS@|$jobs|g" "$here/kellos-toolchain/bootstrap.toml.in" > "$src/bootstrap.toml"

# 6. Build
cd "$src"
PATH=$W/cmake/bin:$PATH run python3 x.py dist rustc rust-std cargo rustfmt rust-src
ls -la "$W"/build/dist/*kellos*
