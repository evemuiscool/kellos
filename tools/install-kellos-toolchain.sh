#!/usr/bin/env bash
# Install the native Kellos Rust toolchain (built by tools/build-kellos-toolchain.sh)
# onto an ext2 image (default disk.img). In Kellos:
#
#   /disk/rust/bin/{rustc,cargo,rustfmt,rustdoc}       musl programs built for Kellos
#   /disk/rust/lib/librustc_driver-*.so, lib/rustlib/x86_64-unknown-kellos/...
#   /disk/etc/profile.d/kellos-toolchain.sh             PATH, CARGO_HOME=/disk/.cargo
#
#   tools/install-kellos-toolchain.sh [image] [dist-dir]
#       dist-dir default: /media/joel/Joel/kellos-toolchain/build/dist (KELLOS_TOOLCHAIN_DIST)
#
# Needs nothing else on the disk: the compiler is dynamically linked against the Kellos
# libc (whose dynamic linker, /lib/ld-kellos-x86_64.so.1, is in the kernel image), and
# links programs with its own rust-lld and the Kellos libc startup files, libc.a and
# libc.so it ships.
# Re-running replaces those files and leaves everything else on the disk alone.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
dist=${2:-${KELLOS_TOOLCHAIN_DIST:-/media/joel/Joel/kellos-toolchain/build/dist}}
target=x86_64-unknown-kellos
ls "$dist"/rustc-*-$target.tar.xz >/dev/null 2>&1 || { echo "install-kellos-toolchain: no rustc-*-$target.tar.xz in $dist (run tools/build-kellos-toolchain.sh)" >&2; exit 1; }
[ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"

stage=$root/target/kellos-toolchain-stage
rm -rf "$stage"
mkdir -p "$stage/rust" "$stage/etc/profile.d" "$stage/unpack"
for c in rustc rust-std cargo rustfmt; do
    t=$(ls "$dist"/$c-*-$target.tar.xz 2>/dev/null | head -1)
    [ -n "$t" ] || { [ "$c" = rustfmt ] && continue; echo "install-kellos-toolchain: missing $c" >&2; exit 1; }
    tar -xJf "$t" -C "$stage/unpack"
done
# Optional, for building Kellos itself on Kellos (tests/selfhost.rs): the standard
# library's source (-Zbuild-std) and core/alloc for x86_64-unknown-none.
for t in "$dist"/rust-src-*.tar.xz "$dist"/rust-std-*-x86_64-unknown-none.tar.xz; do
    [ -f "$t" ] && tar -xJf "$t" -C "$stage/unpack"
done
# Each tarball is <name>/<component>/{bin,lib,...} plus installer files: merge the
# components into one prefix, as their install.sh would.
for comp in "$stage"/unpack/*/*/; do
    [ -d "$comp" ] || continue
    cp -a "$comp". "$stage/rust/"
done
# rust-lld (C++) wants libgcc_s.so.1: from the cross compiler it was built with.
lld=$stage/rust/lib/rustlib/$target/bin/rust-lld
if readelf -d "$lld" 2>/dev/null | grep -q 'libgcc_s.so.1'; then
    gcc_s=$(cd "$dist/../.." && pwd)/cross-kellos/x86_64-linux-musl/lib/libgcc_s.so.1
    [ -f "$gcc_s" ] || { echo "install-kellos-toolchain: rust-lld needs libgcc_s.so.1 ($gcc_s missing)" >&2; exit 1; }
    cp -L "$gcc_s" "$stage/rust/lib/rustlib/$target/lib/"
fi
rm -rf "$stage/unpack" "$stage/rust/share/doc" "$stage/rust/lib/rustlib/"manifest-* "$stage/rust/lib/rustlib/"*.log 2>/dev/null || true
cat > "$stage/etc/profile.d/kellos-toolchain.sh" <<'SH'
# Native Rust toolchain for Kellos (tools/install-kellos-toolchain.sh).
export PATH="/disk/rust/bin:$PATH"
export CARGO_HOME=/disk/.cargo
SH

size=$(du -sb "$stage" | cut -f1)
bs=$(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 + 0 }')
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 + 0 }') * bs ))
if [ "$free" -lt $((size + 64 * 1024 * 1024)) ]; then
    e2fsck -fy "$img" >/dev/null || true
    new=$(( $(stat -L -c %s "$img") + size + 128 * 1024 * 1024 ))
    truncate -s $new "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to $((new >> 20)) MiB"
fi
python3 -I "$root/tools/e2push.py" "$img" "$stage"
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed the $target toolchain ($((size >> 20)) MiB) into $img"
