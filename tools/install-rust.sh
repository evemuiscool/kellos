#!/usr/bin/env bash
# Install the HOST's Linux Rust toolchain onto an ext2 image (default disk.img): a
# fallback for the native Kellos toolchain (tools/build-kellos-toolchain.sh, then
# tools/install-kellos-toolchain.sh). It copies rustup's toolchain (rustc, cargo,
# rustdoc, rustfmt, the x86_64-unknown-linux-gnu std, rust-lld) and, because that rustc
# links through `cc`, the host's GCC driver, binutils (ld, as) and glibc's development
# files. These are all glibc programs, so the image gets glibc too (tools/install-glibc.sh).
# In Kellos:
#
#   /disk/rust-host/bin/{rustc,cargo,rustdoc,rustfmt}   the toolchain
#   /disk/usr/bin/{gcc,cc,ld,as}                    linker driver and binutils
#   /disk/usr/libexec/gcc, /disk/usr/lib/gcc        GCC's own programs and libraries
#   /disk/usr/lib/x86_64-linux-gnu                  crt1.o, libc.so, ... (= /usr/lib/x86_64-linux-gnu)
#   /disk/usr/include                               glibc + Linux headers (for cc / build scripts)
#   /disk/etc/profile.d/rust-host.sh                PATH (after the native toolchain's)
#
#   tools/install-rust.sh [image] [toolchain-dir]   (default: rustup's stable toolchain)
#
# Re-running replaces those files and leaves everything else on the disk alone.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
tc=${2:-$(rustup +stable show home 2>/dev/null || echo "$HOME/.rustup")/toolchains/stable-x86_64-unknown-linux-gnu}
host=x86_64-unknown-linux-gnu
[ -x "$tc/bin/rustc" ] || { echo "install-rust: no toolchain at $tc (rustup toolchain install stable)" >&2; exit 1; }
gccver=$(gcc -dumpversion)
gnu=x86_64-linux-gnu
gcclib=/usr/lib/gcc/$gnu/$gccver
gccexec=/usr/libexec/gcc/$gnu/$gccver
[ -d "$gcclib" ] && [ -d "$gccexec" ] || { echo "install-rust: needs Debian's gcc ($gcclib)" >&2; exit 1; }

[ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"
bash "$root/tools/install-glibc.sh" "$img"

stage=$root/target/rust-stage
rm -rf "$stage"
mkdir -p "$stage"
# ---- the Rust toolchain: /disk/rust-host ----
R=$stage/rust-host
mkdir -p "$R/bin" "$R/lib/rustlib/$host"
for b in rustc cargo rustdoc rustfmt; do [ -x "$tc/bin/$b" ] && cp "$tc/bin/$b" "$R/bin/"; done
cp -P "$tc"/lib/*.so* "$R/lib/"
cp -r "$tc/lib/rustlib/$host/lib" "$tc/lib/rustlib/$host/bin" "$R/lib/rustlib/$host/"
cp "$tc/lib/rustlib/rust-installer-version" "$R/lib/rustlib/" 2>/dev/null || true

# ---- GCC (driver, collect2, cc1, LTO plugin), binutils, glibc dev files: /disk/usr ----
U=$stage/usr
mkdir -p "$U/bin" "$U/libexec/gcc/$gnu/$gccver" "$U/lib/gcc/$gnu/$gccver" "$U/lib/$gnu" "$U/include"
cp "$(readlink -f /usr/bin/gcc)" "$U/bin/gcc"
ln -s gcc "$U/bin/cc"
cp "$(readlink -f /usr/bin/ld.bfd)" "$U/bin/ld"
cp "$(readlink -f /usr/bin/as)" "$U/bin/as"
for f in collect2 lto-wrapper liblto_plugin.so cc1; do
    [ -e "$gccexec/$f" ] && cp "$(readlink -f "$gccexec/$f")" "$U/libexec/gcc/$gnu/$gccver/$f"
done
# GCC's own libraries: startup files, libgcc, headers (not the sanitizers or libstdc++).
for f in "$gcclib"/crt*.o "$gcclib"/libgcc*.a "$gcclib"/libgcc_s.so "$gcclib"/libssp_nonshared.a "$gcclib"/libatomic.*; do
    [ -e "$f" ] && cp -P "$f" "$U/lib/gcc/$gnu/$gccver/"
done
cp -rL "$gcclib/include" "$U/lib/gcc/$gnu/$gccver/"
# glibc's development files (crt1.o, libc.so script, libc_nonshared.a, empty libpthread.a ...)
# and the headers C code needs. dpkg says which files are glibc's and Linux's.
while read -r f; do
    case "$f" in
        /usr/lib/$gnu/*) if [ -L "$f" ] || [ -f "$f" ]; then cp -P "$f" "$U/lib/$gnu/"; fi ;;
        /usr/include/*)  if [ -d "$f" ]; then mkdir -p "$U/${f#/usr/}"; elif [ -e "$f" ]; then mkdir -p "$U/$(dirname "${f#/usr/}")"; cp -P "$f" "$U/${f#/usr/}"; fi ;;
    esac
done < <(dpkg -L libc6-dev linux-libc-dev | grep -E "^/usr/lib/$gnu/[^/]+$|^/usr/include/")
# libgcc_s.so (the -lgcc_s linker script) names libgcc_s.so.1, found in /lib/x86_64-linux-gnu.

# ---- shared libraries of all of the above: /disk/lib/x86_64-linux-gnu ----
L=$stage/lib/$gnu
mkdir -p "$L"
declare -A libs=()
while read -r p; do
    while read -r path; do libs["$path"]=1; done < <(LD_LIBRARY_PATH="$R/lib" ldd "$p" 2>/dev/null | awk '/=> \// { print $3 }')
done < <(find "$R/bin" "$U/bin" "$U/libexec" "$R/lib/rustlib/$host/bin" -type f)
# ... and what the development files name: the targets of libfoo.so symlinks, and the
# libraries the linker scripts (libc.so, libm.so -> libmvec.so.1, ...) refer to.
for f in "$U/lib/$gnu"/*.so; do
    if [ -L "$f" ]; then t=$(readlink "$f"); [ -e "/lib/$gnu/$(basename "$t")" ] && libs["/lib/$gnu/$(basename "$t")"]=1
    elif grep -q '^GROUP\|^INPUT' "$f" 2>/dev/null; then
        for n in $(grep -o '/lib[^ )]*\.so\.[0-9]*' "$f"); do [ -e "$n" ] && [ "${n#/lib64}" = "$n" ] && libs["$n"]=1; done
    fi
done
for l in "${!libs[@]}"; do
    case "$l" in "$R"/*) continue ;; esac   # the toolchain's own libraries (RUNPATH $ORIGIN/../lib)
    cp "$(readlink -f "$l")" "$L/$(basename "$l")"
done

# ---- environment ----
mkdir -p "$stage/etc/profile.d"
cat > "$stage/etc/profile.d/rust-host.sh" <<'SH'
# The host's Linux Rust toolchain (tools/install-rust.sh): rustc, cargo, and cc/ld for linking.
export PATH="$PATH:/disk/rust-host/bin:/disk/usr/bin"
export CARGO_HOME=/disk/.cargo
SH

# ---- write the staged tree into the image ----
size=$(du -sb "$stage" | cut -f1)
bs=$(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 + 0 }')
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 + 0 }') * bs ))
# Files already there get replaced, so their space comes back; count it as needed anyway.
if [ "$free" -lt $((size + 64 * 1024 * 1024)) ]; then
    e2fsck -fy "$img" >/dev/null || true
    new=$(( $(stat -L -c %s "$img") + size + 128 * 1024 * 1024 ))
    truncate -s $new "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to $((new >> 20)) MiB"
fi
python3 -I "$root/tools/e2push.py" "$img" "$stage"
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed $("$tc/bin/rustc" -V) ($((size >> 20)) MiB, GCC $gccver for linking) into $img"
