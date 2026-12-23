#!/usr/bin/env bash
# Install the host's i386 glibc (Debian layout) onto an ext2 image (default
# target/test-disk.img) with 32-bit builds of the glibc test programs, for
# tests/compat32.rs, and any 32-bit host programs named on the command line with every
# library they need. The 32-bit twin of tools/install-glibc.sh. In kellos:
#   /lib/ld-linux.so.2            -> /disk/lib/          (glibc's i386 dynamic linker)
#   /lib/i386-linux-gnu/*.so*     -> /disk/lib/i386-linux-gnu/
#   /disk/bin/ghello32, gthreads32, gxx32, g32test, g32test-lfs, <programs>
#
#   tools/install-glibc32.sh [--runtime] [image] [host-program...]
#
# --runtime: only the libraries (all of glibc's, libstdc++, libgcc_s), no test programs:
# what tools/mkusb.sh puts in every boot image.
#
# Needs the i386 runtime libraries (dpkg --add-architecture i386; libc6:i386,
# libstdc++6:i386) and a gcc that takes -m32, but not libc6-dev-i386 or gcc-multilib:
# user/glibc/crt32.S stands in for their crt1.o, and the programs are linked straight to
# the libraries.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
runtime=false
[ "${1:-}" = --runtime ] && { runtime=true; shift; }
img=${1:-$root/target/test-disk.img}
shift || true
[ -f "$img" ] || { echo "install-glibc32: no $img" >&2; exit 1; }
ld=/lib/ld-linux.so.2
libdir=/lib/i386-linux-gnu
for f in "$ld" "$libdir/libc.so.6" "$libdir/libm.so.6" "$libdir/libgcc_s.so.1" "$libdir/libstdc++.so.6"; do
    [ -e "$f" ] || { echo "install-glibc32: $f missing (install libc6:i386 and libstdc++6:i386)" >&2; exit 1; }
done

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
progs=("$@")
if ! $runtime; then
# The one header the 64-bit libc6-dev lacks: it lists functions that are only stubs.
mkdir -p "$tmp/inc/gnu"
: > "$tmp/inc/gnu/stubs-32.h"
flags=(-m32 -O2 -Wall -pthread -isystem "$tmp/inc" -idirafter /usr/include/x86_64-linux-gnu
       -nostartfiles -nodefaultlibs "$root/user/glibc/crt32.S")
libc=("$libdir/libm.so.6" "$libdir/libc.so.6" "$libdir/libgcc_s.so.1" "$ld")
pie=(-fPIE -pie)
gcc "${pie[@]}" "${flags[@]}" -o "$tmp/ghello32" "$root/user/glibc/ghello.c" "${libc[@]}"
# Not position-independent, as most old programs.
gcc -fno-pie -no-pie "${flags[@]}" -o "$tmp/gthreads32" "$root/user/threads/threadtest.c" "${libc[@]}"
gcc "${pie[@]}" "${flags[@]}" -o "$tmp/g32test" "$root/user/glibc/g32test.c" "${libc[@]}"
gcc "${pie[@]}" "${flags[@]}" -D_FILE_OFFSET_BITS=64 -D_TIME_BITS=64 -o "$tmp/g32test-lfs" "$root/user/glibc/g32test.c" "${libc[@]}"
g++ "${pie[@]}" "${flags[@]}" -std=c++17 -I"/usr/include/x86_64-linux-gnu/c++/$(gcc -dumpversion)" \
    -o "$tmp/gxx32" "$root/user/glibc/gxx.cc" "$libdir/libstdc++.so.6" "${libc[@]}"
progs=("$tmp"/ghello32 "$tmp"/gthreads32 "$tmp"/g32test "$tmp"/g32test-lfs "$tmp"/gxx32 "$@")
fi

# All of glibc's, some of them stubs that older programs name, and libcrypt, once part of
# it; libgcc_s also for pthread_cancel, which dlopens it.
declare -A libs=()
for l in libc.so.6 libm.so.6 libgcc_s.so.1 libstdc++.so.6 librt.so.1 libpthread.so.0 libdl.so.2 libutil.so.1 libresolv.so.2 \
         libanl.so.1 libBrokenLocale.so.1 libnss_files.so.2 libnss_dns.so.2 libnss_compat.so.2 libthread_db.so.1 libcrypt.so.1; do [ -e "$libdir/$l" ] && libs["$libdir/$l"]=1; done
for p in "${progs[@]}"; do
    while read -r path; do libs["$path"]=1; done < <("$ld" --list "$p" | awk '/=> \// { print $3 }' | grep -v '/ld-linux\.so\.2$')
done

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
size=0
for f in "${progs[@]}" "${!libs[@]}" "$ld"; do size=$((size + $(stat -L -c %s "$f"))); done
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 }') * $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 }') ))
if [ "$free" -lt $((size + 8 * 1024 * 1024)) ]; then
    e2fsck -fy "$img" >/dev/null || true
    new=$(( $(stat -c %s "$img") + size + 32 * 1024 * 1024 ))
    truncate -s $new "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to $((new >> 20)) MiB"
fi

# NB: debugfs's mkdir on an existing directory corrupts the filesystem, so check first.
for d in bin lib lib/i386-linux-gnu; do
    exists "$d" || debugfs -w -R "mkdir $d" "$img" >/dev/null 2>&1
done
cmds=$tmp/cmds
: > "$cmds"
put() { # host-file disk-path mode
    exists "$2" && echo "rm $2" >> "$cmds"
    echo "write $1 $2" >> "$cmds"
    echo "sif $2 mode $3" >> "$cmds"
}
put "$(readlink -f "$ld")" lib/ld-linux.so.2 0100755
for l in "${!libs[@]}"; do put "$(readlink -f "$l")" "lib/i386-linux-gnu/$(basename "$l")" 0100644; done
for p in "${progs[@]}"; do put "$(readlink -f "$p")" "bin/$(basename "$p")" 0100755; done
debugfs -w -f "$cmds" "$img" >/dev/null 2>&1
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed i386 glibc, ${#libs[@]} libraries and ${#progs[@]} programs into $img"
