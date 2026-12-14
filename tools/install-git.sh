#!/usr/bin/env bash
# Put Debian's git (the host's) on a Kellos install, on the data partition.
#
#   tools/install-git.sh                          as yourself: glibc into the ramdisk
#                                                 (disk.img), then the boot image
#                                                 (tools/mkusb.sh). Same step as
#                                                 tools/install-claude.sh's first one:
#                                                 either does for both.
#   sudo tools/install-git.sh --to /dev/sdXN      git onto the Kellos data partition
#                                                 (not mounted, ext2/ext3 KELLOS-DATA)
#   tools/install-git.sh --image IMG [--offset BYTES]
#                                                 the same onto an image file (no root;
#                                                 tests)
#
# Layout on the data partition (docs/software.md):
#   opt/git/bin/git                   a wrapper: sets GIT_EXEC_PATH and GIT_TEMPLATE_DIR
#                                     (Debian's git has /usr/lib/git-core compiled in, and
#                                     /usr/lib on Kellos is the kernel's, not persistent),
#                                     then runs the real git
#   opt/git/libexec/git-core/         /usr/lib/git-core: git itself and its helpers
#                                     (git-remote-https, ...)
#   opt/git/share/git-core/templates/ /usr/share/git-core/templates
#   opt/git/lib/                      every library they need that isn't glibc's own
#   usr/local/bin/git -> /opt/git/bin/git
#   etc/ld.so.conf.d/opt-git.conf     /opt/git/lib, and etc/ld.so.cache made from it by
#                                     the host's ldconfig: how glibc's ld.so finds them
#   etc/ssl/certs/ca-certificates.crt the host's CA bundle (if there's none yet), for
#                                     HTTPS remotes (libcurl-gnutls looks there)
# glibc's own libraries (libc, libm, libresolv, ...) stay in the ramdisk, where they
# match its ld.so.
set -euo pipefail
umask 022
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$PATH:/sbin:/usr/sbin"
die() { echo "install-git: $*" >&2; exit 1; }

to="" image="" offset=0
while [ $# -gt 0 ]; do
  case "$1" in
    --to) to="$2"; shift 2 ;;
    --image) image="$2"; shift 2 ;;
    --offset) offset="$2"; shift 2 ;;
    -h|--help) sed -n '2,32p' "$0"; exit 0 ;;
    *) die "unknown argument $1 (--help)" ;;
  esac
done

GIT=/usr/bin/git
CORE=/usr/lib/git-core
TEMPLATES=/usr/share/git-core/templates
[ -x "$GIT" ] && [ -d "$CORE" ] || die "no Debian git here ($GIT, $CORE): sudo apt install git"
[ -d "$TEMPLATES" ] || die "no $TEMPLATES"

# The ELF programs in git-core, and every library they need.
elves() { local f; for f in "$CORE"/*; do [ -f "$f" ] && [ ! -L "$f" ] && head -c4 "$f" | grep -q ELF && echo "$f"; done; }
# glibc's own libraries: these come with glibc in the ramdisk (tools/install-glibc.sh),
# and must match its ld.so, so they aren't copied.
is_glibc() { case "$1" in libc.so.*|libm.so.*|libresolv.so.*|libpthread.so.*|libdl.so.*|librt.so.*|libutil.so.*|libanl.so.*|ld-linux*|libmvec.so.*|libBrokenLocale.so.*|libnss_*|libthread_db.so.*|libcrypt.so.*) return 0 ;; esac; return 1; }

# Step 1: glibc into the ramdisk, and the boot image.
if [ -z "$to" ] && [ -z "$image" ]; then
  [ "$(id -u)" != 0 ] || die "run this step as yourself, not root (it builds the boot image)"
  # GLIBC_LIBS_FOR would also copy git's other libraries into the ramdisk: only glibc's
  # (libresolv) are wanted there, and install-glibc.sh adds that one anyway.
  bash "$ROOT/tools/install-glibc.sh" "$ROOT/disk.img"
  bash "$ROOT/tools/mkusb.sh"
  part="$(lsblk -nrpo NAME,LABEL 2>/dev/null | awk '$2 == "KELLOS-DATA" { print $1; exit }')"
  disk="$( [ -n "$part" ] && lsblk -nrpo PKNAME "$part" 2>/dev/null | head -1 || true)"
  echo
  echo "Next, as root (Kellos not running; the boot image first, then git):"
  echo "  sudo tools/install-disk.sh ${disk:-/dev/<disk>} --update"
  echo "  sudo tools/install-git.sh --to ${part:-/dev/<data partition>}"
  exit 0
fi

# Stage the tree as it goes onto the data partition.
tmp="$(mktemp -d)"; mnt=""
cleanup() { [ -n "$mnt" ] && mountpoint -q "$mnt" && umount "$mnt"; rm -rf "$tmp"; }
trap cleanup EXIT
st="$tmp/stage"
mkdir -p "$st/opt/git/bin" "$st/opt/git/libexec" "$st/opt/git/share/git-core" "$st/opt/git/lib" \
  "$st/usr/local/bin" "$st/etc/ld.so.conf.d" "$st/etc/ssl/certs"
cp -a "$CORE" "$st/opt/git/libexec/git-core"
cp -a "$TEMPLATES" "$st/opt/git/share/git-core/templates"
declare -A libs=()
while read -r name path; do
  is_glibc "$name" || libs["$name"]="$path"
done < <({ ldd "$GIT"; elves | while read -r e; do ldd "$e"; done; } 2>/dev/null | awk '/=> \// { print $1, $3 }' | sort -u)
for name in "${!libs[@]}"; do install -m 644 "$(readlink -f "${libs[$name]}")" "$st/opt/git/lib/$name"; done
cat > "$st/opt/git/bin/git" <<'EOF'
#!/bin/sh
# Debian's git, moved to /opt/git (tools/install-git.sh): tell it where its helpers
# and templates are. Its libraries are in /opt/git/lib (/etc/ld.so.conf.d/opt-git.conf).
GIT_EXEC_PATH=/opt/git/libexec/git-core
GIT_TEMPLATE_DIR=/opt/git/share/git-core/templates
export GIT_EXEC_PATH GIT_TEMPLATE_DIR
# Debian's git defaults to the pager `pager` (Debian's alternatives link), which Kellos
# doesn't have: use BusyBox's less unless you chose one (core.pager in your config
# still wins over this).
if [ -z "${GIT_PAGER:-}" ] && [ -z "${PAGER:-}" ]; then PAGER=less; export PAGER; fi
exec /opt/git/libexec/git-core/git "$@"
EOF
chmod 755 "$st/opt/git/bin/git"
ln -s /opt/git/bin/git "$st/usr/local/bin/git"
echo /opt/git/lib > "$st/etc/ld.so.conf.d/opt-git.conf"
ca=/etc/ssl/certs/ca-certificates.crt
[ -f "$ca" ] || die "no $ca on this host (sudo apt install ca-certificates)"
install -m 644 "$ca" "$st/etc/ssl/certs/ca-certificates.crt"
version="$("$GIT" --version)"
nlibs=${#libs[@]}

# glibc's ld.so reads /etc/ld.so.cache (not ld.so.conf): make one for a root holding
# etc/ld.so.conf and the directories it names. The host's ldconfig does this without
# root (-r only prefixes paths).
make_cache() { # root
  [ -f "$1/etc/ld.so.conf" ] || echo 'include /etc/ld.so.conf.d/*.conf' > "$1/etc/ld.so.conf"
  grep -qs 'ld.so.conf.d' "$1/etc/ld.so.conf" || echo 'include /etc/ld.so.conf.d/*.conf' >> "$1/etc/ld.so.conf"
  ldconfig -r "$1" 2>/dev/null || ldconfig -r "$1"
  ldconfig -r "$1" -p | grep -q '/opt/git/lib/' || die "ldconfig made no cache entries for /opt/git/lib"
}

if [ -n "$to" ]; then
  [ "$(id -u)" = 0 ] || die "--to needs root (sudo)"
  [ -b "$to" ] || die "$to is not a block device"
  fstype="$(blkid -s TYPE -o value "$to")"
  [ "$fstype" = ext3 ] || [ "$fstype" = ext2 ] || die "$to is not ext3 (blkid: $fstype)"
  [ "$(blkid -s LABEL -o value "$to")" = KELLOS-DATA ] || die "$to is not labelled KELLOS-DATA"
  [ -z "$(lsblk -nro MOUNTPOINTS "$to" | grep .)" ] || die "$to is mounted: unmount it first"
  need=$(( $(du -sk "$st" | cut -f1) + 4096 ))
  mnt="$tmp/mnt"; mkdir "$mnt"
  mount -t "$fstype" "$to" "$mnt"
  avail=$(df -k --output=avail "$mnt" | tail -1)
  [ "$avail" -gt "$need" ] || die "$to has $((avail >> 10)) MiB free, git needs $((need >> 10)) MiB"
  # root/ must exist before Kellos's first boot lays the partition out (src/persist.rs).
  [ -d "$mnt/root" ] || install -d -m 700 "$mnt/root"
  install -d -m 755 "$mnt/opt" "$mnt/usr" "$mnt/usr/local" "$mnt/usr/local/bin" "$mnt/etc" \
    "$mnt/etc/ld.so.conf.d" "$mnt/etc/ssl" "$mnt/etc/ssl/certs"
  rm -rf "$mnt/opt/git.new"
  cp -a "$st/opt/git" "$mnt/opt/git.new"
  rm -rf "$mnt/opt/git"; mv "$mnt/opt/git.new" "$mnt/opt/git"
  ln -sfn /opt/git/bin/git "$mnt/usr/local/bin/git"
  install -m 644 "$st/etc/ld.so.conf.d/opt-git.conf" "$mnt/etc/ld.so.conf.d/opt-git.conf"
  # A CA bundle already there is the user's (or an earlier install's): keep it.
  [ -e "$mnt/etc/ssl/certs/ca-certificates.crt" ] || install -m 644 "$st/etc/ssl/certs/ca-certificates.crt" "$mnt/etc/ssl/certs/"
  make_cache "$mnt"
  sync
  umount "$mnt"; mnt=""
  echo "installed $version ($nlibs libraries) onto $to as /opt/git"
  exit 0
fi

# --image: debugfs, no root, no mount. For tests: the image must not have /opt/git yet.
[ -f "$image" ] || die "no image $image"
fs="$image?offset=$offset"
ex() { debugfs -R "stat $1" "$fs" 2>/dev/null | grep -q '^Inode:'; }
label="$(debugfs -R stats "$fs" 2>/dev/null | sed -n 's/^Filesystem volume name: *//p')"
[ "$label" = KELLOS-DATA ] || die "$image (offset $offset) is not a KELLOS-DATA filesystem (label '$label')"
ex /opt/git && die "$image already has /opt/git (--image is for fresh test images)"
for f in /etc/ld.so.conf /etc/ld.so.cache; do ex "$f" && die "$image already has $f (--image is for fresh test images)"; done
make_cache "$st"
cmds="$tmp/cmds"; : > "$cmds"
ex /root || printf 'mkdir /root\nsif /root mode 040700\n' >> "$cmds"
# Every directory, file and symlink of the stage, parents first.
(cd "$st" && find . -mindepth 1 | sed 's|^\./||' | sort) | while read -r p; do
  s="$st/$p"
  if [ -L "$s" ]; then
    ex "/$p" && echo "rm /$p"
    echo "symlink /$p $(readlink "$s")"
  elif [ -d "$s" ]; then
    ex "/$p" || printf 'mkdir /%s\nsif /%s mode 04%s\n' "$p" "$p" "$(stat -c %a "$s" | sed 's/^/0000/; s/.*\(...\)$/0\1/')"
  else
    ex "/$p" && echo "rm /$p"
    printf 'write %s /%s\nsif /%s mode 010%s\n' "$s" "$p" "$p" "$(stat -c %a "$s" | sed 's/^/0000/; s/.*\(....\)$/\1/')"
  fi
done >> "$cmds"
debugfs -w -f "$cmds" "$fs" >/dev/null 2>&1
e2fsck -fn "$fs" >/dev/null 2>&1 || die "$image fails e2fsck after writing"
echo "installed $version ($nlibs libraries) onto $image (offset $offset) as /opt/git"
