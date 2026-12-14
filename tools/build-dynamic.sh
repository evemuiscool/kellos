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
#     lib/ld-kellos-x86_64.so.1 the Kellos libc's libc.so (tools/build-kellos-libc.sh):
#                               dynamic linker + C library of Kellos-native C programs
#     usr/lib/kplugin.so        test library built against it, loaded by kclibtest
#     usr/bin/kclibtest, kclibtest-static   user/kellos/kclibtest.c built with kellos-gcc
#     usr/bin/kabiinfo, kabiinfo-static, labiinfo   user/kellos/abiinfo.c: kellos_abi_info
#                               through the Kellos libc, and as raw syscall 1024 from musl
#     usr/bin/rabiinfo          user/kellos/abiinfo.rs (std::os::kellos), if KELLOS_RUSTC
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
# A Linux musl program making the Kellos-only system call 1024 itself: ENOSYS.
"${cc[@]}" -fPIE -pie "$root/user/kellos/abiinfo.c" -o "$out/usr/bin/labiinfo"

# The Kellos C library (musl fork) and programs built against it: Kellos-native without
# anything added, since its start files carry the Kellos ABI note. ld-musl stays: Linux
# musl programs (BusyBox, bash, the ones above) still use it.
bash "$root/tools/build-kellos-libc.sh"
kl=$tp/kellos-libc
cp "$kl/lib/libc.so" "$out/lib/ld-kellos-x86_64.so.1"
strip --strip-unneeded "$out/lib/ld-kellos-x86_64.so.1"
kcc=("$kl/bin/kellos-gcc" -O2 -Wall -Wextra -g0)
"${kcc[@]}" -fPIC -shared "$root/user/kellos/kplugin.c" -o "$out/usr/lib/kplugin.so"
"${kcc[@]}" -fPIE -pie -pthread "$root/user/kellos/kclibtest.c" -o "$out/usr/bin/kclibtest"
"${kcc[@]}" -static -pthread -DKCLIB_STATIC "$root/user/kellos/kclibtest.c" -o "$out/usr/bin/kclibtest-static"
# kellos_abi_info() through the Kellos libc (<kellos/abi.h>), dynamic and static.
"${kcc[@]}" -fPIE -pie "$root/user/kellos/abiinfo.c" -o "$out/usr/bin/kabiinfo"
"${kcc[@]}" -static "$root/user/kellos/abiinfo.c" -o "$out/usr/bin/kabiinfo-static"
# kellos_abi_info from Rust (std::os::kellos, the libc crate), cross-built on this
# machine when a rustc for x86_64-unknown-kellos is given: KELLOS_RUSTC, e.g. the
# toolchain build's stage 1 compiler (<work-dir>/build/x86_64-unknown-linux-gnu/stage1/bin/rustc).
if [ -n "${KELLOS_RUSTC:-}" ]; then
    RUSTC_BOOTSTRAP=1 "$KELLOS_RUSTC" --target x86_64-unknown-kellos -O "$root/user/kellos/abiinfo.rs" -o "$out/usr/bin/rabiinfo"
fi
strip "$out"/usr/bin/* "$out"/usr/lib/*
find "$out" -type f | sort | sed "s|$out||"
