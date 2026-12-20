# The native Rust toolchain for Kellos (tools/build-kellos-toolchain.sh's dist tarballs,
# KELLOS_TOOLCHAIN_DIST): rustc, cargo, rustdoc, rustfmt and the standard library for
# x86_64-unknown-kellos, all native Kellos programs on the Kellos C library; with the
# standard library's source and x86_64-unknown-none's, so Kellos can build its kernel. Laid out as
# tools/install-kellos-toolchain.sh --data does it: /opt/rust, and
# /etc/profile.d/rust.sh (PATH, CARGO_HOME=/root/.cargo). It links programs with its own
# rust-lld and the Kellos libc files it ships, so it needs nothing else.
. "$ROOT/tools/lib/config.sh" "$ROOT"
pkg_name=rust
pkg_version=$(ls "$KELLOS_TOOLCHAIN_DIST"/rustc-*-x86_64-unknown-kellos.tar.xz 2>/dev/null | sed -n 's|.*/rustc-\(.*\)-x86_64-unknown-kellos.tar.xz|\1|p' | head -1)
# The package's own revision after the toolchain's version: raise it when the package
# changes but the toolchain doesn't, so `kpkg upgrade` sees it (2: rust-src added).
pkg_version=${pkg_version:+$pkg_version-2}
pkg_summary="Rust compiler, cargo and std for Kellos (native toolchain)"
pkg_runtime=kellos
build() {
  local dist="$KELLOS_TOOLCHAIN_DIST" target=x86_64-unknown-kellos c t comp
  [ -n "$pkg_version" ] || { echo "rust.sh: no rustc-*-$target.tar.xz in $dist (tools/build-kellos-toolchain.sh)" >&2; return 1; }
  mkdir -p unpack opt/rust etc/profile.d
  for c in rustc rust-std cargo rustfmt; do
    t=$(ls "$dist"/$c-*-$target.tar.xz 2>/dev/null | head -1)
    [ -n "$t" ] || { [ "$c" = rustfmt ] && continue; echo "rust.sh: missing $c" >&2; return 1; }
    tar -xJf "$t" -C unpack
  done
  # The standard library's source (cargo -Zbuild-std, as building Kellos needs) and
  # core/alloc for x86_64-unknown-none: rustup's rust-src component, in the same package
  # since a package may only fill its own /opt/<name>.
  for t in "$dist"/rust-src-*.tar.xz "$dist"/rust-std-*-x86_64-unknown-none.tar.xz; do
    [ -f "$t" ] || { echo "rust.sh: missing $t" >&2; return 1; }
    tar -xJf "$t" -C unpack
  done
  # Each tarball is <name>/<component>/{bin,lib,...} plus installer files.
  for comp in unpack/*/*/; do [ -d "$comp" ] && cp -a "$comp". opt/rust/; done
  # rust-lld (C++) wants libgcc_s.so.1, from the cross compiler it was built with.
  local lld=opt/rust/lib/rustlib/$target/bin/rust-lld
  if readelf -d "$lld" 2>/dev/null | grep -q 'libgcc_s.so.1'; then
    local gcc_s="$KELLOS_TOOLCHAIN_DIR/cross-kellos/x86_64-linux-musl/lib/libgcc_s.so.1"
    [ -f "$gcc_s" ] || { echo "rust.sh: rust-lld needs $gcc_s" >&2; return 1; }
    cp -L "$gcc_s" "opt/rust/lib/rustlib/$target/lib/"
  fi
  rm -rf unpack opt/rust/share/doc opt/rust/lib/rustlib/manifest-* opt/rust/lib/rustlib/*.log opt/rust/lib/rustlib/install.log
  cat > etc/profile.d/rust.sh <<'SH'
# Native Rust toolchain for Kellos, /opt/rust (kpkg install rust).
export CARGO_HOME=/root/.cargo
case ":$PATH:" in *":/opt/rust/bin:"*) ;; *) PATH="/opt/rust/bin:$PATH" ;; esac
case ":$PATH:" in *":$CARGO_HOME/bin:"*) ;; *) PATH="$CARGO_HOME/bin:$PATH" ;; esac
export PATH
SH
}
