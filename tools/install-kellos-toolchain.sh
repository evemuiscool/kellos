#!/usr/bin/env bash
# Install the native Kellos Rust toolchain (built by tools/build-kellos-toolchain.sh)
# onto an ext2 image (default disk.img). In Kellos:
#
#   /disk/rust/bin/{rustc,cargo,rustfmt,rustdoc}       musl programs built for Kellos
#   /disk/rust/lib/librustc_driver-*.so, lib/rustlib/x86_64-unknown-kellos/...
#   /disk/etc/profile.d/kellos-toolchain.sh             PATH, CARGO_HOME (/root/.cargo with a
#                                                       data partition, else /disk/.cargo)
#
#   tools/install-kellos-toolchain.sh [image] [dist-dir]
#       dist-dir default: /media/joel/Joel/kellos-toolchain/build/dist (KELLOS_TOOLCHAIN_DIST)
#
# Or onto an installed Kellos's data partition (docs/persistence.md), which lasts
# across boots and Kellos updates: /opt/rust, with /etc/profile.d/rust.sh
# (CARGO_HOME=/root/.cargo). tools/install-disk.sh does this by default.
#
#   sudo tools/install-kellos-toolchain.sh --data /dev/sdXN [dist-dir]   (not mounted)
#   tools/install-kellos-toolchain.sh --data IMG --offset BYTES [dist-dir] (image; tests)
#
# Needs nothing else on the disk: the compiler is dynamically linked against the Kellos
# libc (whose dynamic linker, /lib/ld-kellos-x86_64.so.1, is in the kernel image), and
# links programs with its own rust-lld and the Kellos libc startup files, libc.a and
# libc.so it ships.
# Re-running replaces those files and leaves everything else on the disk alone.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
data="" offset=0
if [ "${1:-}" = --data ]; then
    data=$2; shift 2
    [ "${1:-}" = --offset ] && { offset=$2; shift 2; }
    set -- "" "${1:-}"
fi
img=${1:-$root/disk.img}
dist=${2:-${KELLOS_TOOLCHAIN_DIST:-/media/joel/Joel/kellos-toolchain/build/dist}}
prefix=/disk/rust
[ -n "$data" ] && prefix=/opt/rust
target=x86_64-unknown-kellos
ls "$dist"/rustc-*-$target.tar.xz >/dev/null 2>&1 || { echo "install-kellos-toolchain: no rustc-*-$target.tar.xz in $dist (run tools/build-kellos-toolchain.sh)" >&2; exit 1; }
[ -n "$data" ] || [ -f "$img" ] || bash "$root/tools/mkdisk.sh" "$img"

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
if [ -n "$data" ]; then
    # The data partition's layout: opt/rust, etc/profile.d/rust.sh. /opt/*/bin is on
    # login shells' PATH already.
    mkdir -p "$stage/opt"; mv "$stage/rust" "$stage/opt/rust"
    cat > "$stage/etc/profile.d/rust.sh" <<'SH'
# Native Rust toolchain for Kellos, /opt/rust (tools/install-kellos-toolchain.sh --data).
export CARGO_HOME=/root/.cargo
case ":$PATH:" in *":/opt/rust/bin:"*) ;; *) PATH="/opt/rust/bin:$PATH" ;; esac
case ":$PATH:" in *":$CARGO_HOME/bin:"*) ;; *) PATH="$CARGO_HOME/bin:$PATH" ;; esac
export PATH
SH
    size=$(du -sb "$stage" | cut -f1)
    if [ -b "$data" ]; then
        [ "$(id -u)" = 0 ] || { echo "install-kellos-toolchain: --data $data needs root (sudo)" >&2; exit 1; }
        fstype=$(blkid -s TYPE -o value "$data")
        { [ "$fstype" = ext3 ] || [ "$fstype" = ext2 ]; } && [ "$(blkid -s LABEL -o value "$data")" = KELLOS-DATA ] \
            || { echo "install-kellos-toolchain: $data is not an ext3 KELLOS-DATA partition" >&2; exit 1; }
        [ -z "$(lsblk -nro MOUNTPOINTS "$data" | grep .)" ] || { echo "install-kellos-toolchain: $data is mounted: unmount it first" >&2; exit 1; }
        mnt=$(mktemp -d)
        trap 'mountpoint -q "$mnt" && umount "$mnt"; rmdir "$mnt" 2>/dev/null; rm -rf "$stage"' EXIT
        mount -t "$fstype" "$data" "$mnt"
        avail=$(( $(df -k --output=avail "$mnt" | tail -1) * 1024 ))
        old=$(du -sb "$mnt/opt/rust" 2>/dev/null | cut -f1 || echo 0)
        [ "$avail" -gt $(( size - ${old:-0} + (64 << 20) )) ] || { echo "install-kellos-toolchain: $data has $((avail >> 20)) MiB free, the toolchain needs $((size >> 20)) MiB" >&2; exit 1; }
        # root/ must exist before Kellos's first boot lays the partition out (src/persist.rs).
        [ -d "$mnt/root" ] || install -d -m 700 "$mnt/root"
        install -d -m 755 "$mnt/opt" "$mnt/etc" "$mnt/etc/profile.d"
        rm -rf "$mnt/opt/rust.new"
        cp -a "$stage/opt/rust" "$mnt/opt/rust.new"
        chown -R 0:0 "$mnt/opt/rust.new"
        rm -rf "$mnt/opt/rust"; mv "$mnt/opt/rust.new" "$mnt/opt/rust"
        install -m 644 -o 0 -g 0 "$stage/etc/profile.d/rust.sh" "$mnt/etc/profile.d/rust.sh"
        sync; umount "$mnt"
    else
        fs="$data?offset=$offset"
        label=$(debugfs -R stats "$fs" 2>/dev/null | sed -n 's/^Filesystem volume name: *//p')
        [ "$label" = KELLOS-DATA ] || { echo "install-kellos-toolchain: $data (offset $offset) is not KELLOS-DATA ('$label')" >&2; exit 1; }
        debugfs -R "stat /root" "$fs" 2>/dev/null | grep -q '^Inode:' || debugfs -w -f - "$fs" >/dev/null 2>&1 <<CMDS
mkdir /root
sif /root mode 040700
CMDS
        python3 -I "$root/tools/e2push.py" "$fs" "$stage" >/dev/null
        e2fsck -fn "$fs" >/dev/null 2>&1 || { echo "install-kellos-toolchain: $data fails e2fsck after writing" >&2; exit 1; }
    fi
    rm -rf "$stage"
    echo "installed the $target toolchain ($((size >> 20)) MiB) onto $data as /opt/rust"
    exit 0
fi
cat > "$stage/etc/profile.d/kellos-toolchain.sh" <<'SH'
# Native Rust toolchain for Kellos (tools/install-kellos-toolchain.sh).
export PATH="/disk/rust/bin:$PATH"
# On an install with a data partition /root lasts across boots (/disk is a ramdisk
# there): keep crates and `cargo install`ed programs in it.
if [ -f /data/.kellos-layout ]; then export CARGO_HOME=/root/.cargo; else export CARGO_HOME=/disk/.cargo; fi
case ":$PATH:" in *":$CARGO_HOME/bin:"*) ;; *) PATH="$CARGO_HOME/bin:$PATH" ;; esac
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
