# Debian's git (the host's), moved to /opt/git as tools/install-git.sh does it (see
# docs/software.md): its helpers and templates under /opt/git, its libraries (not
# glibc's own) in /opt/git/lib, found through /etc/ld.so.conf.d/opt-git.conf.
pkg_name=git
pkg_version=$(dpkg-query -W -f='${Version}' git | sed 's/^[0-9]*://')
pkg_summary="Distributed version control (Debian's git)"
pkg_runtime=glibc
pkg_depends="ca-certificates"
build() {
  local core=/usr/lib/git-core templates=/usr/share/git-core/templates
  [ -x /usr/bin/git ] && [ -d "$core" ] || { echo "git.sh: no Debian git here (apt install git)" >&2; return 1; }
  mkdir -p opt/git/bin opt/git/libexec opt/git/share/git-core opt/git/lib usr/local/bin etc/ld.so.conf.d
  cp -a "$core" opt/git/libexec/git-core
  cp -a "$templates" opt/git/share/git-core/templates
  # Every library git and its helpers load, except glibc's own (they come with glibc
  # in the ramdisk and must match its ld.so).
  local f name path
  { ldd /usr/bin/git; for f in "$core"/*; do [ -f "$f" ] && [ ! -L "$f" ] && head -c4 "$f" | grep -q ELF && ldd "$f"; done; } 2>/dev/null |
    awk '/=> \// { print $1, $3 }' | sort -u | while read -r name path; do
      case "$name" in libc.so.*|libm.so.*|libresolv.so.*|libpthread.so.*|libdl.so.*|librt.so.*|libutil.so.*|libanl.so.*|ld-linux*|libmvec.so.*|libBrokenLocale.so.*|libnss_*|libthread_db.so.*|libcrypt.so.*) continue ;; esac
      install -m 644 "$(readlink -f "$path")" "opt/git/lib/$name"
    done
  cat > opt/git/bin/git <<'SH'
#!/bin/sh
# Debian's git, moved to /opt/git: tell it where its helpers and templates are. Its
# libraries are in /opt/git/lib (/etc/ld.so.conf.d/opt-git.conf).
GIT_EXEC_PATH=/opt/git/libexec/git-core
GIT_TEMPLATE_DIR=/opt/git/share/git-core/templates
export GIT_EXEC_PATH GIT_TEMPLATE_DIR
# Debian's default pager, `pager`, doesn't exist on Kellos: BusyBox's less, unless you
# chose one (core.pager still wins).
if [ -z "${GIT_PAGER:-}" ] && [ -z "${PAGER:-}" ]; then PAGER=less; export PAGER; fi
exec /opt/git/libexec/git-core/git "$@"
SH
  chmod 755 opt/git/bin/git
  ln -s /opt/git/bin/git usr/local/bin/git
  echo /opt/git/lib > etc/ld.so.conf.d/opt-git.conf
}
