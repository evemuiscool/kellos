#!/usr/bin/env bash
# kpkg, Kellos's package manager (docs/packages.md), for the ramdisk. Its source is its
# own repository, https://github.com/evemuiscool/kpkg, checked out at KELLOS_PKG
# (tools/lib/config.sh; default ../kpkg, cloned if it isn't there).
#   user/prebuilt/kpkg/usr/bin/kpkg   a native Kellos program (x86_64-unknown-kellos,
#                                     static, on the Kellos libc), cross-built with the
#                                     Kellos toolchain's stage 1 compiler
#                                     (KELLOS_TOOLCHAIN_DIR, tools/build-kellos-toolchain.sh);
#                                     without one, a Linux static glibc build instead
#                                     (KPKG_LINUX=1 forces that)
#   user/prebuilt/kpkg/sbin/ldconfig  the host's (Debian's is static-pie): kpkg runs it
#                                     after each change, for glibc's /etc/ld.so.cache
# build.rs puts the tree into the root filesystem, as it does tools/build-disktools.sh's.
# Also builds the host's kpkg and kpkg-repo (target/kpkg-host/release/), as kpkg's
# tools/pkg-build.sh does.
#
# The native build works as the toolchain's own does (tools/kellos-toolchain/): kpkg's
# crates are vendored into target/kpkg-native, given target_os = "kellos" wherever they
# have Linux code (rewrite-cfgs.py), and the libc crate is the toolchain's Kellos port
# (pinned to its version, with cc pinned to one rewrite-cfgs.py knows).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/lib/config.sh" "$ROOT"
out="$ROOT/user/prebuilt/kpkg"
die() { echo "build-kpkg: $*" >&2; exit 1; }
if [ ! -d "$KELLOS_PKG" ]; then
  git clone "${KELLOS_PKG_REPO:-https://github.com/evemuiscool/kpkg.git}" "$KELLOS_PKG" || die "can't clone kpkg into $KELLOS_PKG (set KELLOS_PKG in kellos.env)"
fi
src="$KELLOS_PKG/kpkg"
man="$src/Cargo.toml"
[ -f "$man" ] || die "$KELLOS_PKG doesn't look like a kpkg checkout (no kpkg/Cargo.toml)"

# The host's tools. From /, so the kernel's .cargo/config.toml (its target, build-std)
# doesn't apply.
( cd / && cargo +nightly build -q --release --manifest-path "$man" --target-dir "$ROOT/target/kpkg-host" )

W="$KELLOS_TOOLCHAIN_DIR"
rustc1="$W/build/x86_64-unknown-linux-gnu/stage1/bin/rustc"
klibc=$(ls -d "$W"/rustc-*-src/vendor/libc-0.2.180 2>/dev/null | head -1 || true)
if [ -z "${KPKG_LINUX:-}" ] && [ -x "$rustc1" ] && [ -n "$klibc" ]; then
  bash "$ROOT/tools/build-kellos-libc.sh"
  kl="$ROOT/third_party/kellos-libc"
  nat="$ROOT/target/kpkg-native"
  stamp="$(cat "$man" "$src/Cargo.lock" "$0" "$ROOT/tools/kellos-toolchain/rewrite-cfgs.py" | sha256sum | cut -c1-16)"
  if [ "$(cat "$nat/.stamp" 2>/dev/null)" != "$stamp" ]; then
    rm -rf "$nat"; mkdir -p "$nat"
    cp "$man" "$src/Cargo.lock" "$nat/"
    ( cd "$nat"
      cargo +nightly update -q -p libc --precise 0.2.180
      cargo +nightly update -q -p cc --precise 1.2.55
      cargo +nightly vendor -q --versioned-dirs vendor >/dev/null
      python3 "$ROOT/tools/kellos-toolchain/rewrite-cfgs.py" "$nat" >/dev/null
      mkdir -p .cargo
      printf '[source.crates-io]\nreplace-with = "vendored"\n[source.vendored]\ndirectory = "vendor"\n[patch.crates-io]\nlibc = { path = "%s" }\n' "$klibc" > .cargo/config.toml )
    echo "$stamp" > "$nat/.stamp"
  fi
  rm -rf "$nat/src"; cp -r "$src/src" "$nat/src"
  ( cd "$nat" && RUSTC="$rustc1" CC_x86_64_unknown_kellos="$kl/bin/kellos-gcc" AR_x86_64_unknown_kellos=ar \
      cargo +nightly build --offline --release --target x86_64-unknown-kellos --bin kpkg > "$nat/build.log" 2>&1 ) ||
    { grep -E '^error' -A6 "$nat/build.log" | head -40; die "the native build failed ($nat/build.log; KPKG_LINUX=1 builds the Linux one)"; }
  bin="$nat/target/x86_64-unknown-kellos/release/kpkg"
  readelf -n "$bin" | grep -q 'Kellos' || die "$bin has no Kellos ABI note"
  kind="native Kellos"
else
  [ -z "${KPKG_LINUX:-}" ] && echo "build-kpkg: no Kellos toolchain at $W (stage 1 rustc + its libc crate): building the Linux static glibc kpkg" >&2
  ( cd / && RUSTFLAGS="-C target-feature=+crt-static" cargo +nightly build -q --release --manifest-path "$man" \
      --target x86_64-unknown-linux-gnu --target-dir "$ROOT/target/kpkg" --bin kpkg )
  bin="$ROOT/target/kpkg/x86_64-unknown-linux-gnu/release/kpkg"
  kind="Linux static glibc"
fi
file "$bin" | grep -Eq 'static-pie linked|statically linked' || die "$bin came out dynamically linked"
ld=/sbin/ldconfig
file -L "$ld" | grep -q 'static' || die "$ld is not statically linked (it must run without glibc's ld.so)"
rm -rf "$out"
install -D -m 755 "$bin" "$out/usr/bin/kpkg"
install -D -m 755 "$ld" "$out/sbin/ldconfig"
echo "build-kpkg: $kind kpkg ($(stat -c %s "$out/usr/bin/kpkg") bytes) and ldconfig in $out"
