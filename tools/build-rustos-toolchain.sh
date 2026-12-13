#!/usr/bin/env bash
# Build the native Rust toolchain for rust-os: rustc, cargo, rustfmt and rust-lld that
# run ON rust-os and compile FOR it, target x86_64-unknown-rustos (target_os = "rustos",
# musl ABI, linked by rust-lld with no C toolchain needed on rust-os).
#
#   tools/build-rustos-toolchain.sh <work-dir> [jobs]      (needs ~60 GB in <work-dir>)
#
# Steps (each skipped when already done, so it can be re-run after a failure):
#   1. Rust 1.95.0 source tarball (checked against its published SHA-256)
#   2. a musl GCC cross compiler (musl-cross-make): C/C++ compiler for LLVM on rust-os
#   3. CMake (Kitware's release binary; LLVM needs it)
#   4. tools/rustos-toolchain/rewrite-cfgs.py: target_os = "rustos" gets the Linux code
#      in std, libc and every vendored crate
#   5. tools/rustos-toolchain/rust-1.95.0-rustos.patch (on top of that; regenerate it with
#      make-patch.sh): the x86_64-unknown-rustos target, `rustos` as an OS in LLVM's
#      Triple, std::env::consts::OS, bootstrap support
#   6. x.py dist: LLVM + stage 1 rustc for this machine, then LLVM, rustc, cargo, rustfmt,
#      rust-lld cross-compiled for rust-os, and std for rust-os
#
# The result is <work-dir>/build/dist/{rustc,rust-std,cargo,rustfmt}-*-x86_64-unknown-rustos.tar.xz;
# tools/install-rustos-toolchain.sh puts them on a disk image.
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

# 2. musl cross compiler (x86_64-linux-musl-gcc/g++, musl 1.2.5 like rust-os's own)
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

# 3. CMake
if [ ! -x "$W/cmake/bin/cmake" ]; then
    t=cmake-$CMAKE_VER-linux-x86_64
    curl -fsSLO "https://github.com/Kitware/CMake/releases/download/v$CMAKE_VER/$t.tar.gz"
    curl -fsSL "https://github.com/Kitware/CMake/releases/download/v$CMAKE_VER/cmake-$CMAKE_VER-SHA-256.txt" | grep " $t.tar.gz" | sha256sum -c
    tar xzf "$t.tar.gz" && ln -sfn "$t" cmake
fi

# 4 + 5. Patch the source (once)
if [ ! -f "$src/.rustos-patched" ]; then
    python3 -I "$here/rustos-toolchain/rewrite-cfgs.py" "$src"
    patch -d "$src" -p1 --forward < "$here/rustos-toolchain/rust-$RUST_VER-rustos.patch"
    touch "$src/.rustos-patched"
fi
sed "s|@WORK@|$W|g; s|@JOBS@|$jobs|g" "$here/rustos-toolchain/bootstrap.toml.in" > "$src/bootstrap.toml"

# 6. Build
cd "$src"
PATH=$W/cmake/bin:$PATH run python3 x.py dist rustc rust-std cargo rustfmt
ls -la "$W"/build/dist/*rustos*
