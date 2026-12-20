#!/usr/bin/env bash
# kpkg, Kellos's package manager (pkg/kpkg, docs/packages.md), for the ramdisk:
#   user/prebuilt/kpkg/usr/bin/kpkg   static (glibc, crt-static), like the GUI's programs
#   user/prebuilt/kpkg/sbin/ldconfig  the host's (Debian's is static-pie): kpkg runs it
#                                     after each change, for /etc/ld.so.cache
# build.rs puts the tree into the root filesystem, as it does tools/build-disktools.sh's.
# Also builds the host's kpkg and kpkg-repo (target/kpkg-host/release/) for
# tools/pkg-build.sh.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
out="$ROOT/user/prebuilt/kpkg"
man="$ROOT/pkg/kpkg/Cargo.toml"
# From /, so the kernel's .cargo/config.toml (its target, build-std) doesn't apply.
( cd / && RUSTFLAGS="-C target-feature=+crt-static" cargo +nightly build -q --release --manifest-path "$man" \
    --target x86_64-unknown-linux-gnu --target-dir "$ROOT/target/kpkg" --bin kpkg )
( cd / && cargo +nightly build -q --release --manifest-path "$man" --target-dir "$ROOT/target/kpkg-host" )
ld=/sbin/ldconfig
file -L "$ld" | grep -q 'static' || { echo "build-kpkg: $ld is not statically linked (it must run without glibc's ld.so)" >&2; exit 1; }
rm -rf "$out"
install -D -m 755 "$ROOT/target/kpkg/x86_64-unknown-linux-gnu/release/kpkg" "$out/usr/bin/kpkg"
install -D -m 755 "$ld" "$out/sbin/ldconfig"
file "$out/usr/bin/kpkg" | grep -Eq 'static-pie linked|statically linked' || { echo "build-kpkg: kpkg came out dynamically linked" >&2; exit 1; }
ls -l "$out/usr/bin/kpkg" "$out/sbin/ldconfig"
