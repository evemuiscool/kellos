#!/usr/bin/env bash
# Install the host's glibc (Debian layout) onto an ext2 image (default disk.img), with
# the glibc test programs from user/glibc/ and any host programs named on the command
# line, plus every shared library they need (found with the host's ldd). In kellos:
#   /lib64/ld-linux-x86-64.so.2     -> /disk/lib64/        (glibc's dynamic linker)
#   /lib/x86_64-linux-gnu/*.so*     -> /disk/lib/x86_64-linux-gnu/
#   /disk/bin/ghello, gxx, gthreads, <programs>           (on PATH)
#   /usr/bin/ldd                    -> /disk/bin/ldd       (glibc's; it runs both word sizes)
#
#   tools/install-glibc.sh [image] [host-program...]      e.g. /usr/bin/ls /usr/bin/stat
#
# Re-running replaces those files and leaves everything else on the disk alone.
# GLIBC_LIBS_FOR="prog..." adds the libraries those programs need without copying the
# programs themselves (tools/install-claude.sh: Claude Code lives on the data partition).
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
shift || true
[ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"
ld=/lib64/ld-linux-x86-64.so.2
libdir=/lib/x86_64-linux-gnu
[ -e "$ld" ] && [ -d "$libdir" ] || { echo "install-glibc: needs a Debian/Ubuntu-style x86_64 glibc host" >&2; exit 1; }

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
gcc -O2 -Wall -o "$tmp/ghello" "$root/user/glibc/ghello.c" -lm
g++ -O2 -Wall -std=c++17 -o "$tmp/gxx" "$root/user/glibc/gxx.cc"
gcc -O2 -Wall -pthread -o "$tmp/gthreads" "$root/user/threads/threadtest.c"
progs=("$tmp/ghello" "$tmp/gxx" "$tmp/gthreads" "$@")

# Libraries: everything the programs need, plus libm (ghello dlopens it), libgcc_s
# (pthread_cancel dlopens it to unwind the cancelled thread) and the compat stubs below.
declare -A libs=(["$libdir/libm.so.6"]=1)
[ -e "$libdir/libgcc_s.so.1" ] && libs["$libdir/libgcc_s.so.1"]=1
# glibc 2.34 moved these into libc.so.6, but programs built against older glibc (Claude
# Code, many binary releases) still name them: they are small stubs.
for l in librt.so.1 libpthread.so.0 libdl.so.2 libutil.so.1; do [ -e "$libdir/$l" ] && libs["$libdir/$l"]=1; done
# libresolv is glibc's too (it must match this ld.so), so it lives here, not with the
# programs that need it (git's curl, on the data partition: tools/install-git.sh).
[ -e "$libdir/libresolv.so.2" ] && libs["$libdir/libresolv.so.2"]=1
# So do the rest of glibc's (and libcrypt, once part of it): kpkg's packages leave all of
# them out, counting on the ramdisk's.
for l in libanl.so.1 libmvec.so.1 libBrokenLocale.so.1 libnss_files.so.2 libnss_dns.so.2 libnss_compat.so.2 libthread_db.so.1 libcrypt.so.1 libstdc++.so.6; do
    [ -e "$libdir/$l" ] && libs["$libdir/$l"]=1
done
for p in "${progs[@]}" ${GLIBC_LIBS_FOR:-}; do
    while read -r path; do libs["$path"]=1; done < <(ldd "$p" | awk '/=> \// { print $3 }')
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
for d in bin lib lib64 lib/x86_64-linux-gnu; do
    exists "$d" || debugfs -w -R "mkdir $d" "$img" >/dev/null 2>&1
done
cmds=$tmp/cmds
: > "$cmds"
put() { # host-file disk-path mode
    exists "$2" && echo "rm $2" >> "$cmds"
    echo "write $1 $2" >> "$cmds"
    echo "sif $2 mode $3" >> "$cmds"
}
put "$(readlink -f "$ld")" lib64/ld-linux-x86-64.so.2 0100755
for l in "${!libs[@]}"; do put "$(readlink -f "$l")" "lib/x86_64-linux-gnu/$(basename "$l")" 0100644; done
for p in "${progs[@]}"; do put "$(readlink -f "$p")" "bin/$(basename "$p")" 0100755; done
[ -f /usr/bin/ldd ] && put /usr/bin/ldd bin/ldd 0100755
debugfs -w -f "$cmds" "$img" >/dev/null 2>&1
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed glibc ($(ldd --version | head -1 | awk '{ print $NF }')), ${#libs[@]} libraries and ${#progs[@]} programs into $img"
