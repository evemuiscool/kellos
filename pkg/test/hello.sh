# A package for tests/pkg.rs: version $HELLO_VERSION (1.0 or 2.0) of a script, a
# conffile, and (in 1.0 only) files the upgrade must take away.
pkg_name=hello
pkg_version=${HELLO_VERSION:-1.0}
pkg_summary="Says hello (kpkg's test package)"
pkg_runtime=static
pkg_conffiles="etc/hello/hello.conf"
build() {
  mkdir -p opt/hello/bin usr/local/bin etc/hello
  cat > opt/hello/bin/hello <<SH
#!/bin/sh
. /etc/hello/hello.conf
echo "\$greeting from hello $pkg_version"
SH
  chmod 755 opt/hello/bin/hello
  ln -s /opt/hello/bin/hello usr/local/bin/hello
  if [ "$pkg_version" = 1.0 ]; then
    echo greeting=hi > etc/hello/hello.conf
    mkdir -p opt/hello/share && echo old > opt/hello/share/old.txt
    ln -s /opt/hello/bin/hello usr/local/bin/hello-old
  else
    echo greeting=hello > etc/hello/hello.conf
  fi
}
