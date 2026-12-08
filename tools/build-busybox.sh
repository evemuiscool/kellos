#!/usr/bin/env bash
# Build a static BusyBox against musl for rust-os.
#   tools/build-busybox.sh      -> user/prebuilt/busybox
# Downloads musl and BusyBox sources into third_party/ (gitignored) on first run.
set -euo pipefail
MUSL=musl-1.2.5
BB=busybox-1.37.0
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
mkdir -p "$tp/dl" "$root/user/prebuilt"
cd "$tp/dl"
[ -f $MUSL.tar.gz ] || curl -fsSLO https://musl.libc.org/releases/$MUSL.tar.gz
[ -f $BB.tar.bz2 ] || curl -fsSLO https://busybox.net/downloads/$BB.tar.bz2

# musl, installed into third_party/musl (gives us musl-gcc).
if [ ! -x "$tp/musl/bin/musl-gcc" ]; then
    rm -rf "$tp/build-musl" && mkdir -p "$tp/build-musl" && cd "$tp/build-musl"
    tar xf "$tp/dl/$MUSL.tar.gz" --strip-components=1
    ./configure --prefix="$tp/musl" --disable-shared >/dev/null
    make -j"$(nproc)" >/dev/null
    make install >/dev/null
fi

# Linux UAPI headers for musl-gcc (BusyBox includes <linux/...>): borrow the host's.
kh=$tp/kernel-headers
if [ ! -d "$kh" ]; then
    mkdir -p "$kh"
    for d in linux asm-generic mtd; do [ -d /usr/include/$d ] && ln -s /usr/include/$d "$kh/$d"; done
    ln -s /usr/include/x86_64-linux-gnu/asm "$kh/asm"
fi

src=$tp/build-busybox
if [ ! -d "$src" ]; then
    mkdir -p "$src" && cd "$src"
    tar xf "$tp/dl/$BB.tar.bz2" --strip-components=1
fi
cd "$src"
if [ ! -f .config ] || [ "$root/tools/busybox.config" -nt .config ]; then
    make defconfig >/dev/null
    # Apply our overrides (static, link address, applets that don't build against musl).
    while IFS= read -r line; do
        [[ -z "$line" ]] && continue
        [[ "$line" == \#* && "$line" != "# CONFIG_"* ]] && continue
        key=${line%%=*}; key=${key#\# }; key=${key%% is not set}
        sed -i "/^$key=/d; /^# $key is not set/d" .config
        echo "$line" >> .config
    done < "$root/tools/busybox.config"
    (yes "" || true) | make oldconfig >/dev/null
fi
make -j"$(nproc)" CC="$tp/musl/bin/musl-gcc -isystem $kh" HOSTCC=gcc busybox >/dev/null
cp busybox_unstripped "$root/user/prebuilt/busybox.debug" 2>/dev/null || true
strip -o "$root/user/prebuilt/busybox" busybox
./busybox --list > "$root/user/prebuilt/busybox.applets"
ls -l "$root/user/prebuilt/busybox"
