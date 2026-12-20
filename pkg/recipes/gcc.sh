# Native GCC and binutils for Kellos (tools/build-kellos-gcc.sh: static Kellos programs
# on the Kellos C library), in /opt/gcc. /etc/profile.d/gcc.sh puts them on PATH, and
# /etc/ld-kellos-x86_64.path.d/gcc.path lets the programs they build find
# libstdc++.so.6 and libgcc_s.so.1.
. "$ROOT/tools/lib/config.sh" "$ROOT"
G="$KELLOS_TOOLCHAIN_DIR/native-gcc"
gcc_ver=$(ls "$G/lib/gcc/x86_64-linux-musl" 2>/dev/null | sort -V | tail -1)
binutils_ver=$(ls "$KELLOS_TOOLCHAIN_DIR"/musl-cross-make-native/sources/binutils-*.tar* 2>/dev/null | sed -n 's|.*binutils-\([0-9.]*\)\.tar.*|\1|p' | sort -V | tail -1)
pkg_name=gcc
pkg_version=${gcc_ver}${binutils_ver:+-binutils${binutils_ver}}
pkg_summary="GNU C and C++ compilers and binutils, native for Kellos"
pkg_runtime=static
build() {
  [ -x "$G/bin/gcc" ] && [ -n "$gcc_ver" ] || { echo "gcc.sh: no native GCC in $G (tools/build-kellos-gcc.sh)" >&2; return 1; }
  mkdir -p opt etc/profile.d etc/ld-kellos-x86_64.path.d
  cp -a "$G" opt/gcc
  # The compilers' sysroot is /, but Kellos has no /usr/include: the C library's
  # headers are in /opt/gcc/include, searched last (-idirafter), after libstdc++'s,
  # whose <cstdlib> and friends #include_next them. (C_INCLUDE_PATH or
  # CPLUS_INCLUDE_PATH would put them first, and C++ wouldn't compile.) Its libraries
  # are in /opt/gcc/lib, on gcc's own search path.
  local spec=opt/gcc/lib/gcc/x86_64-linux-musl/$gcc_ver/specs
  python3 - "$spec" <<'PY'
import sys
p = sys.argv[1]; s = open(p).read()
old = "*cpp:\n%{posix:-D_POSIX_SOURCE} %{pthread:-D_REENTRANT}\n"
if old not in s: sys.exit(f"gcc.sh: no *cpp spec to extend in {p}")
open(p, "w").write(s.replace(old, old[:-1] + " -idirafter /opt/gcc/include\n"))
PY
  cat > etc/profile.d/gcc.sh <<'SH'
# Native GCC and binutils for Kellos, /opt/gcc (kpkg install gcc).
case ":$PATH:" in *":/opt/gcc/bin:"*) ;; *) PATH="/opt/gcc/bin:$PATH" ;; esac
export PATH
SH
  echo /opt/gcc/lib > etc/ld-kellos-x86_64.path.d/gcc.path
}
