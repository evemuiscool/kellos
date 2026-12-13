#!/usr/bin/env bash
# Shared libraries for kellos: musl's libc.so (which is also its dynamic linker) and
# dynamically linked test programs from user/dyn/.
#   tools/build-dynamic.sh   -> user/prebuilt/dynroot/  (a tree the kernel embeds in /)
#     lib/ld-musl-x86_64.so.1   musl 1.2.5 libc.so: dynamic linker + C library
#     usr/lib/libdemo.so        test library linked into dynhello
#     usr/lib/plugin.so         test library loaded with dlopen by dltest
#     usr/bin/dynhello, dltest  PIE programs using the above
#     usr/bin/threadtest        POSIX threads test (user/threads/threadtest.c)
#     usr/bin/dynabi, kdynabi   ABI personality test, unbranded and Kellos-branded
# Downloads musl into third_party/ on first run (shared with tools/build-busybox.sh).
set -euo pipefail
MUSL=musl-1.2.5
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
out=$root/user/prebuilt/dynroot
mkdir -p "$tp/dl"
cd "$tp/dl"
[ -f $MUSL.tar.gz ] || curl -fsSLO https://musl.libc.org/releases/$MUSL.tar.gz

# A second musl install with the shared library (tools/build-busybox.sh's is static
# only, so its musl-gcc keeps producing static programs).
md=$tp/musl-dyn
if [ ! -f "$md/lib/libc.so" ]; then
    rm -rf "$tp/build-musl-dyn" && mkdir -p "$tp/build-musl-dyn" && cd "$tp/build-musl-dyn"
    tar xf "$tp/dl/$MUSL.tar.gz" --strip-components=1
    ./configure --prefix="$md" --syslibdir=/lib --enable-shared >/dev/null
    make -j"$(nproc)" >/dev/null
    make install DESTDIR= syslibdir="$md/syslib" >/dev/null
fi

rm -rf "$out" && mkdir -p "$out/lib" "$out/usr/lib" "$out/usr/bin"
cp "$md/lib/libc.so" "$out/lib/ld-musl-x86_64.so.1"
strip --strip-unneeded "$out/lib/ld-musl-x86_64.so.1"
cc=("$md/bin/musl-gcc" -O2 -Wall -Wextra -g0)
d=$root/user/dyn
"${cc[@]}" -fPIC -shared -Wl,-soname,libdemo.so "$d/libdemo.c" -o "$out/usr/lib/libdemo.so"
"${cc[@]}" -fPIC -shared "$d/plugin.c" -o "$out/usr/lib/plugin.so"
# musl-gcc links against $md/lib; at run time the interpreter is /lib/ld-musl-x86_64.so.1.
"${cc[@]}" -fPIE -pie "$d/dynhello.c" -L"$out/usr/lib" -ldemo -o "$out/usr/bin/dynhello"
"${cc[@]}" -fPIE -pie -rdynamic "$d/dltest.c" -o "$out/usr/bin/dltest"
"${cc[@]}" -fPIE -pie -pthread "$root/user/threads/threadtest.c" -o "$out/usr/bin/threadtest"
# The same program twice: as Linux, and branded Kellos-native (docs/abi.md) by linking
# the ABI note into the main executable only.
"${cc[@]}" -fPIE -pie "$d/dynabi.c" -L"$out/usr/lib" -ldemo -o "$out/usr/bin/dynabi"
"${cc[@]}" -fPIE -pie "$d/dynabi.c" "$root/user/kellos/note.S" -L"$out/usr/lib" -ldemo -o "$out/usr/bin/kdynabi"
strip "$out"/usr/bin/* "$out"/usr/lib/*
find "$out" -type f | sort | sed "s|$out||"
