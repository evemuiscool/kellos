#!/usr/bin/env bash
# Make the disk for building Kellos on Kellos (tests/selfhost.rs): everything the
# kernel's `cargo build` needs, with no network and no host tools. In Kellos:
#
#   /disk/rust          the native Rust toolchain, with rust-src and x86_64-unknown-none
#                       (tools/install-kellos-toolchain.sh)
#   /disk/gcc           native GCC and binutils (tools/build-kellos-gcc.sh), for csrc/
#                       and user/build.sh
#   /disk/vendor        every crate the build uses: the kernel's, user/rust-hello's and
#                       the standard library's (-Zbuild-std), from `cargo vendor`
#   /disk/.cargo/config.toml   crates.io -> /disk/vendor, offline
#   /disk/src/kellos    this source tree (tracked and untracked-but-not-ignored files,
#                       plus user/prebuilt), as it is now
#
#   tools/install-selfhost.sh <image> [work-dir]
#       work-dir: tools/build-kellos-toolchain.sh's (default KELLOS_TOOLCHAIN_DIR, kellos.env)
#
# The image gets KELLOS_SELFHOST_FREE (default 3 GiB) of free space for the build.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=$1
. "$root/tools/lib/config.sh" "$root"
W=${2:-$KELLOS_TOOLCHAIN_DIR}
dist=$W/build/dist
[ -x "$W/native-gcc/bin/gcc" ] || { echo "install-selfhost: no $W/native-gcc (run tools/build-kellos-gcc.sh)" >&2; exit 1; }
src_tar=$(ls "$dist"/rust-src-*.tar.xz 2>/dev/null | head -1)
[ -n "$src_tar" ] || { echo "install-selfhost: no rust-src in $dist (rebuild with tools/build-kellos-toolchain.sh)" >&2; exit 1; }
ls "$dist"/rust-std-*-x86_64-unknown-none.tar.xz >/dev/null 2>&1 \
    || { echo "install-selfhost: no rust-std for x86_64-unknown-none in $dist" >&2; exit 1; }

rm -f "$img"
bash "$root/tools/install-kellos-toolchain.sh" "$img" "$dist"

stage=$root/target/selfhost-stage
rm -rf "$stage"
mkdir -p "$stage/src/kellos" "$stage/.cargo"
cp -a "$W/native-gcc" "$stage/gcc"
# The compilers' sysroot is /, but Kellos has no /usr/include: point them at their own.
mkdir -p "$stage/etc/profile.d"
cat > "$stage/etc/profile.d/kellos-gcc.sh" <<'SH'
# Native GCC and binutils for Kellos (tools/build-kellos-gcc.sh, tools/install-selfhost.sh).
export PATH="/disk/gcc/bin:$PATH"
export C_INCLUDE_PATH=/disk/gcc/include CPLUS_INCLUDE_PATH=/disk/gcc/include LIBRARY_PATH=/disk/gcc/lib
SH

# The tree: what git knows of (and new files), not build output or ignored files.
(cd "$root" && git ls-files -z --cached --others --exclude-standard | xargs -0 -I{} cp --parents -a {} "$stage/src/kellos/" 2>/dev/null || true)
(cd "$root" && git ls-files -z --deleted | xargs -0 -I{} rm -f "$stage/src/kellos/{}")
rm -rf "$stage/src/kellos/user/prebuilt"   # (a symlink to it, in some checkouts)
mkdir -p "$stage/src/kellos/user/prebuilt"
cp -aL "$root/user/prebuilt/." "$stage/src/kellos/user/prebuilt/"

# Crates: vendored against the standard library of the toolchain being installed.
lib=$stage/rust-src
mkdir -p "$lib" && tar -xJf "$src_tar" -C "$lib" --strip-components=2
(cd "$root" && RUSTC_BOOTSTRAP=1 cargo +stable vendor -q --locked \
    --sync "$lib/lib/rustlib/src/rust/library/Cargo.toml" --sync user/rust-hello/Cargo.toml \
    "$stage/vendor" >/dev/null)
rm -rf "$lib"
cat > "$stage/.cargo/config.toml" <<'EOF'
# Building Kellos on Kellos (tools/install-selfhost.sh): crates from /disk/vendor only.
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "/disk/vendor"

[net]
offline = true
EOF

size=$(du -sb "$stage" | cut -f1)
extra=${KELLOS_SELFHOST_FREE:-$((3 << 30))}
e2fsck -fy "$img" >/dev/null || true
truncate -s $(( $(stat -L -c %s "$img") + size * 2 + extra )) "$img"
resize2fs -f "$img" >/dev/null 2>&1
python3 -I "$root/tools/e2push.py" "$img" "$stage"
rm -rf "$stage"
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "install-selfhost: filesystem check failed on $img" >&2; exit 1; }
echo "install-selfhost: $img ($(( $(stat -L -c %s "$img") >> 20 )) MiB)"
