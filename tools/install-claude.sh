#!/usr/bin/env bash
# Put Claude Code (the host's `claude`, a glibc program) on a Kellos install.
#
#   tools/install-claude.sh                       as yourself: glibc into the ramdisk
#                                                 (disk.img), then the boot image
#                                                 (tools/mkusb.sh)
#   sudo tools/install-claude.sh --to /dev/sdXN   the claude program onto the Kellos data
#                                                 partition (not mounted, ext3 KELLOS-DATA)
#        [--with-login]                           also copy your login (see below)
#        [--claude PATH]                          another claude binary (default: the
#                                                 one `claude` on PATH runs)
#   tools/install-claude.sh --image IMG [--offset BYTES] [--with-login]
#                                                 the same onto an image file (no root;
#                                                 tests)
#
# Layout (docs/claude-code.md):
#   ramdisk /lib64/ld-linux-x86-64.so.2, /lib/x86_64-linux-gnu/*  glibc (the boot image;
#           tools/install-glibc.sh), replaced with the kernel by install-disk.sh --update
#   data    opt/claude/bin/claude              the program (on PATH as /opt/claude/bin)
#           usr/local/bin/claude -> /opt/claude/bin/claude   (for non-login shells)
#           root/.claude/, root/.claude.json   your login, only with --with-login (mode 600)
#
# The data partition must not be mounted; Kellos must not be running from it.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
export PATH="$PATH:/sbin:/usr/sbin"
die() { echo "install-claude: $*" >&2; exit 1; }

to="" image="" offset=0 login=false claude=""
while [ $# -gt 0 ]; do
  case "$1" in
    --to) to="$2"; shift 2 ;;
    --image) image="$2"; shift 2 ;;
    --offset) offset="$2"; shift 2 ;;
    --with-login) login=true; shift ;;
    --claude) claude="$2"; shift 2 ;;
    -h|--help) sed -n '2,24p' "$0"; exit 0 ;;
    *) die "unknown argument $1 (--help)" ;;
  esac
done
if [ -z "$claude" ]; then
  c="$(command -v claude 2>/dev/null || true)"
  # Under sudo, PATH may not have ~/.local/bin: try the invoking user's.
  [ -n "$c" ] || { h="$(getent passwd "${SUDO_USER:-$USER}" | cut -d: -f6)"; [ -x "$h/.local/bin/claude" ] && c="$h/.local/bin/claude"; }
  [ -n "$c" ] || die "no claude on PATH: --claude PATH"
  claude="$(readlink -f "$c")"
fi
[ -f "$claude" ] && [ -x "$claude" ] || die "$claude is not an executable file"
file -L "$claude" | grep -q 'ELF 64-bit.*x86-64' || die "$claude is not an x86-64 ELF program"
user_home="$(getent passwd "${SUDO_USER:-$USER}" | cut -d: -f6)"

# Step 1: glibc into the ramdisk, and the boot image.
if [ -z "$to" ] && [ -z "$image" ]; then
  [ "$(id -u)" != 0 ] || die "run this step as yourself, not root (it builds the boot image)"
  GLIBC_LIBS_FOR="$claude" bash "$ROOT/tools/install-glibc.sh" "$ROOT/disk.img"
  bash "$ROOT/tools/mkusb.sh"
  part="$(lsblk -nrpo NAME,LABEL 2>/dev/null | awk '$2 == "KELLOS-DATA" { print $1; exit }')"
  echo
  echo "Next, as root (Kellos not running; the boot image first, then the program):"
  disk="$( [ -n "$part" ] && lsblk -nrpo PKNAME "$part" 2>/dev/null | head -1 || true)"
  echo "  sudo tools/install-disk.sh ${disk:-/dev/<disk>} --update"
  echo "  sudo tools/install-claude.sh --to ${part:-/dev/<data partition>} [--with-login]"
  exit 0
fi

# Step 2: the program (and, if asked, the login) onto the data partition.
creds="$user_home/.claude/.credentials.json"
cfg="$user_home/.claude.json"
if $login; then
  [ -f "$creds" ] || [ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" ] \
    || die "--with-login: no $creds (log in on Debian first, or see docs/claude-code.md)"
fi
tmp="$(mktemp -d)"; mnt=""
cleanup() { [ -n "$mnt" ] && mountpoint -q "$mnt" && umount "$mnt"; rm -rf "$tmp"; }
trap cleanup EXIT

if [ -n "$to" ]; then
  [ "$(id -u)" = 0 ] || die "--to needs root (sudo)"
  [ -b "$to" ] || die "$to is not a block device"
  [ "$(blkid -s TYPE -o value "$to")" = ext3 ] || [ "$(blkid -s TYPE -o value "$to")" = ext2 ] \
    || die "$to is not ext3 (blkid: $(blkid -s TYPE -o value "$to"))"
  [ "$(blkid -s LABEL -o value "$to")" = KELLOS-DATA ] || die "$to is not labelled KELLOS-DATA"
  [ -z "$(lsblk -nro MOUNTPOINTS "$to" | grep .)" ] || die "$to is mounted: unmount it first"
  need=$(( $(stat -c %s "$claude") / 1024 + 4096 ))
  mnt="$tmp/mnt"; mkdir "$mnt"
  # ext3 explicitly: mounting as ext4 is fine too, but keeps Linux from adding nothing.
  mount -t "$(blkid -s TYPE -o value "$to")" "$to" "$mnt"
  avail=$(df -k --output=avail "$mnt" | tail -1)
  [ "$avail" -gt "$need" ] || die "$to has $((avail >> 10)) MiB free, Claude Code needs $((need >> 10)) MiB"
  install -d -m 755 "$mnt/opt" "$mnt/opt/claude" "$mnt/opt/claude/bin" "$mnt/usr" "$mnt/usr/local" "$mnt/usr/local/bin"
  # root/ must exist before Kellos's first boot lays the partition out, or that boot
  # would take opt/ for an old stick's home directory (src/persist.rs).
  [ -d "$mnt/root" ] || install -d -m 700 "$mnt/root"
  install -m 755 "$claude" "$mnt/opt/claude/bin/claude.new"
  mv -f "$mnt/opt/claude/bin/claude.new" "$mnt/opt/claude/bin/claude"
  ln -sfn /opt/claude/bin/claude "$mnt/usr/local/bin/claude"
  if $login; then
    install -d -m 700 "$mnt/root/.claude"
    [ -f "$creds" ] && install -m 600 "$creds" "$mnt/root/.claude/.credentials.json"
    [ -f "$cfg" ] && install -m 600 "$cfg" "$mnt/root/.claude.json"
  fi
  sync
  umount "$mnt"; mnt=""
  echo "installed $(basename "$claude") ($("$claude" --version 2>/dev/null | head -1)) onto $to as /opt/claude/bin/claude$($login && echo ", with your login")"
  exit 0
fi

# --image: debugfs, no root, no mount.
[ -f "$image" ] || die "no image $image"
fs="$image?offset=$offset"
ex() { debugfs -R "stat $1" "$fs" 2>/dev/null | grep -q '^Inode:'; }
label="$(debugfs -R stats "$fs" 2>/dev/null | sed -n 's/^Filesystem volume name: *//p')"
[ "$label" = KELLOS-DATA ] || die "$image (offset $offset) is not a KELLOS-DATA filesystem (label '$label')"
cmds="$tmp/cmds"; : > "$cmds"
for d in opt opt/claude opt/claude/bin usr usr/local usr/local/bin; do ex "/$d" || echo "mkdir /$d" >> "$cmds"; done
ex /root || printf 'mkdir /root\nsif /root mode 040700\n' >> "$cmds"
ex /opt/claude/bin/claude && echo "rm /opt/claude/bin/claude" >> "$cmds"
printf 'write %s /opt/claude/bin/claude\nsif /opt/claude/bin/claude mode 0100755\n' "$claude" >> "$cmds"
ex /usr/local/bin/claude && echo "rm /usr/local/bin/claude" >> "$cmds"
echo "symlink /usr/local/bin/claude /opt/claude/bin/claude" >> "$cmds"
if $login; then
  ex /root/.claude || printf 'mkdir /root/.claude\nsif /root/.claude mode 040700\n' >> "$cmds"
  for pair in "$creds:/root/.claude/.credentials.json" "$cfg:/root/.claude.json"; do
    src="${pair%%:*}"; dst="${pair##*:}"
    [ -f "$src" ] || continue
    ex "$dst" && echo "rm $dst" >> "$cmds"
    printf 'write %s %s\nsif %s mode 0100600\n' "$src" "$dst" "$dst" >> "$cmds"
  done
fi
debugfs -w -f "$cmds" "$fs" >/dev/null 2>&1
e2fsck -fn "$fs" >/dev/null 2>&1 || die "$image fails e2fsck after writing"
echo "installed $(basename "$claude") onto $image (offset $offset) as /opt/claude/bin/claude"
