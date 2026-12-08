#!/usr/bin/env bash
# Build a static GNU bash (musl + ncurses for readline) for rust-os:
#   tools/build-bash.sh      -> user/prebuilt/bash  (embedded in the kernel as /bin/bash)
# Reuses the musl and ncurses that tools/build-busybox.sh / tools/build-python.sh build.
set -euo pipefail
BASH_V=bash-5.3
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
[ -x "$tp/musl/bin/musl-gcc" ] || "$root/tools/build-busybox.sh"
[ -f "$tp/ncurses/lib/libncursesw.a" ] || { echo "run tools/build-python.sh first (it builds ncurses)" >&2; exit 1; }
kh=$tp/kernel-headers
CC="$tp/musl/bin/musl-gcc -isystem $kh"
mkdir -p "$tp/dl" && cd "$tp/dl"
[ -f $BASH_V.tar.gz ] || curl -fsSLO https://ftp.gnu.org/gnu/bash/$BASH_V.tar.gz

src=$tp/build-bash
if [ ! -f "$src/Makefile" ]; then
    rm -rf "$src" && mkdir -p "$src" && cd "$src"
    tar xf "$tp/dl/$BASH_V.tar.gz" --strip-components=1
    CC="$CC" CPPFLAGS="-I$tp/ncurses/include" \
    LDFLAGS="-static -L$tp/ncurses/lib -Wl,-Ttext-segment=0x40400000 -Wl,-z,noexecstack" \
    bash_cv_termcap_lib=libncursesw \
    ./configure --host=x86_64-pc-linux-musl --build=x86_64-pc-linux-gnu \
        --enable-static-link --without-bash-malloc --disable-nls --with-curses \
        --prefix=/ >configure.log 2>&1 || { tail -30 configure.log; exit 1; }
fi
cd "$src"
make -j"$(nproc)" TERMCAP_LIB=-lncursesw >make.log 2>&1 || { grep -E "error:|\*\*\*|undefined reference" make.log | head -30 || true; exit 1; }
mkdir -p "$root/user/prebuilt"
strip -o "$root/user/prebuilt/bash" bash
ls -l "$root/user/prebuilt/bash"
