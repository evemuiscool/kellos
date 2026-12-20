# A native Kellos package for tests/pkg.rs: a program and the shared library it needs,
# both built with kellos-gcc (the Kellos C library: branded, /lib/ld-kellos-x86_64.so.1),
# the library found through /etc/ld-kellos-x86_64.path.d/hello-native.path.
pkg_name=hello-native
pkg_version=1.0
pkg_summary="Says hello from a Kellos library (kpkg's native test package)"
pkg_runtime=kellos
build() {
  bash "$ROOT/tools/build-kellos-libc.sh"
  local cc="$ROOT/third_party/kellos-libc/bin/kellos-gcc" src
  src="$(mktemp -d)"
  cat > "$src/kgreet.c" <<'C'
#include <stdio.h>
void kgreet(const char *who) { printf("hello %s, from libkgreet.so\n", who); }
C
  cat > "$src/main.c" <<'C'
void kgreet(const char *who);
int main(void) { kgreet("native Kellos"); return 0; }
C
  mkdir -p opt/hello-native/bin opt/hello-native/lib usr/local/bin etc/ld-kellos-x86_64.path.d
  "$cc" -O2 -fPIC -shared -Wl,-soname,libkgreet.so.1 "$src/kgreet.c" -o opt/hello-native/lib/libkgreet.so.1
  ln -s libkgreet.so.1 "$src/libkgreet.so"; cp -P "$src/libkgreet.so" opt/hello-native/lib/ 2>/dev/null || true
  "$cc" -O2 -fPIE -pie "$src/main.c" -L opt/hello-native/lib -l:libkgreet.so.1 -o opt/hello-native/bin/hello-native
  rm -f opt/hello-native/lib/libkgreet.so
  strip opt/hello-native/bin/hello-native opt/hello-native/lib/libkgreet.so.1
  readelf -n opt/hello-native/bin/hello-native | grep -q Kellos || { echo "hello-native.sh: not a Kellos program" >&2; return 1; }
  ln -s /opt/hello-native/bin/hello-native usr/local/bin/hello-native
  echo /opt/hello-native/lib > etc/ld-kellos-x86_64.path.d/hello-native.path
  rm -rf "$src"
}
