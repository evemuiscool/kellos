#!/usr/bin/env bash
# Build Kellos: everything from a fresh clone to the boot image, in one command.
#
#   tools/build.sh [options]
#
#   --release           release kernel (default: debug, like cargo)
#   --nvidia            link NVIDIA's driver in (built by tools/build-nvidia.sh the first
#                       time) and put its firmware and Vulkan in the ramdisk (the
#                       default when kellos.env sets KELLOS_NVIDIA)
#   --amdgpu            link Linux's amdgpu in (built by tools/build-amdgpu.sh, which fetches
#                       the Linux source) and put this host's AMD firmware in the ramdisk
#   --no-gui            boot image without the GUI (kellos-gui)
#   --deps              rebuild BusyBox, bash, Dropbear, musl and the Kellos libc even when built
#   --check             only check the host has what the build needs
#   --update-disk DEV   then install it: sudo tools/install-disk.sh DEV --update
#   --flash DEV         then write it to a USB stick: sudo tools/flashusb.sh DEV
#   (anything after --  goes to tools/mkusb.sh, e.g. -- --netconsole 192.168.1.2:6666)
#
# Steps, each skipped when its result is there and up to date:
#   1. user/build.sh                 Kellos's own test programs (user/bin)
#   2. tools/build-busybox.sh        BusyBox  } user/prebuilt, embedded in the kernel;
#      tools/build-python.sh         CPython + ncurses } sources downloaded into
#      tools/build-bash.sh           bash     } third_party/
#      tools/build-dropbear.sh       SSH (Dropbear)
#      tools/build-disktools.sh      e2fsprogs, dosfstools, sfdisk (/usr/sbin)
#      tools/build-dynamic.sh        musl + Kellos libc dynamic linkers
#   3. tools/build-nvidia.sh         with --nvidia: target/nvidia/nv-kernel.o
#      tools/build-amdgpu.sh        with --amdgpu: target/amdgpu/linux.o
#   4. kellos-gui                    cloned into KELLOS_GUI if it isn't there
#   5. tools/mkusb.sh                the kernel (cargo), the ramdisk, the boot image:
#                                    target/usb/kellos-usb.img
#
# Machine-specific paths (the toolchain's build directory, the kellos-gui checkout) go
# in kellos.env: see kellos.env.example. The result's versions are written to
# target/usb/BUILD-INFO.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. "$ROOT/tools/lib/config.sh" "$ROOT"

GUI_REPO="${KELLOS_GUI_REPO:-https://github.com/evemuiscool/kellos-gui.git}"
release=false amdgpu=$([ -n "${KELLOS_AMDGPU:-}" ] && echo true || echo false) nvidia=$([ -n "${KELLOS_NVIDIA:-}" ] && echo true || echo false) gui=true deps=false check_only=false update_disk="" flash="" mkusb_args=()
while [ $# -gt 0 ]; do
  case "$1" in
    --release) release=true; shift ;;
    --nvidia) nvidia=true; shift ;;
    --amdgpu) amdgpu=true; shift ;;
    --no-gui) gui=false; shift ;;
    --deps) deps=true; shift ;;
    --check) check_only=true; shift ;;
    --update-disk) update_disk="${2:?--update-disk DEV}"; shift 2 ;;
    --flash) flash="${2:?--flash DEV}"; shift 2 ;;
    --) shift; mkusb_args+=("$@"); break ;;
    -h|--help) sed -n '2,35p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "build: unknown option $1 (--help)" >&2; exit 2 ;;
  esac
done
[ -n "$update_disk" ] && [ -n "$flash" ] && { echo "build: --update-disk or --flash, not both" >&2; exit 2; }

step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
die() { echo "build: $*" >&2; exit 1; }

# ---- the host ----
step "checking the host"
missing=() pkgs=()
need() { # command debian-package
  command -v "$1" >/dev/null 2>&1 || { missing+=("$1"); pkgs+=("$2"); }
}
need git git; need curl curl; need gcc gcc; need g++ g++; need make make; need patch patch; need xz xz-utils; need python3 python3
need debugfs e2fsprogs; need mkfs.ext2 e2fsprogs; need e2fsck e2fsprogs
need mkfs.fat dosfstools; need sfdisk fdisk; need rustup rustup
if [ ${#missing[@]} -gt 0 ]; then
  echo "missing: ${missing[*]}"
  echo "install:  sudo apt install $(printf '%s\n' "${pkgs[@]}" | sort -u | tr '\n' ' ')"
  [ "${missing[*]}" = rustup ] || exit 1
  echo "rustup:   curl https://sh.rustup.rs -sSf | sh   (the nightly in rust-toolchain.toml installs itself)"
  exit 1
fi
command -v qemu-system-x86_64 >/dev/null || echo "note: no qemu-system-x86_64 (apt install qemu-system-x86 ovmf): fine for building, needed for cargo run / cargo test"
echo "ok: tree $ROOT ($(git -C "$ROOT" describe --always --dirty 2>/dev/null || echo 'not a git checkout'))"
echo "    kellos-gui: $KELLOS_GUI$([ -d "$KELLOS_GUI" ] || echo ' (not there yet: will be cloned)')"
echo "    toolchain:  $KELLOS_TOOLCHAIN_DIST$(ls "$KELLOS_TOOLCHAIN_DIST"/rustc-*-x86_64-unknown-kellos.tar.xz >/dev/null 2>&1 || echo ' (not built: install-disk.sh will skip /opt/rust)')"
$check_only && exit 0

# ---- 1. user programs ----
step "1/5 user programs (user/build.sh)"
bash user/build.sh >/dev/null
echo "user/bin: $(ls user/bin | wc -l) programs"

# ---- 2. what the kernel embeds from third_party ----
step "2/5 BusyBox, Python, bash, musl, Kellos libc (user/prebuilt, third_party)"
pb=user/prebuilt
if $deps || [ ! -x "$pb/busybox" ]; then bash tools/build-busybox.sh; else echo "busybox: built"; fi
# Python (on the ramdisk) also builds the ncurses bash links against.
if $deps || [ ! -x third_party/python-root/bin/python3 ] || [ ! -f third_party/ncurses/lib/libncursesw.a ]; then
  bash tools/build-python.sh
else
  echo "python: built"
fi
if $deps || [ ! -x "$pb/bash" ]; then bash tools/build-bash.sh; else echo "bash: built"; fi
if $deps || [ ! -x "$pb/dropbearmulti" ] || [ tools/build-dropbear.sh -nt "$pb/dropbearmulti" ]; then bash tools/build-dropbear.sh; else echo "dropbear: built"; fi
if $deps || [ ! -x "$pb/disktools/usr/sbin/resize2fs" ] || [ ! -x "$pb/disktools/usr/sbin/sfdisk" ] || [ ! -x "$pb/disktools/usr/sbin/kellos-blk" ] || [ tools/disktools/kellos-blk.c -nt "$pb/disktools/usr/sbin/kellos-blk" ]; then
  bash tools/build-disktools.sh >/dev/null
fi
echo "disk tools: $(ls "$pb/disktools/usr/sbin" | tr '\n' ' ')"
if $deps || [ ! -e "$pb/dynroot/lib/ld-musl-x86_64.so.1" ] || [ ! -e "$pb/dynroot/lib/ld-kellos-x86_64.so.1" ]; then
  bash tools/build-dynamic.sh
else
  echo "dynroot: built"
fi

# ---- 3. NVIDIA ----
if $nvidia; then
  step "3/5 NVIDIA driver (tools/build-nvidia.sh)"
  if [ ! -f target/nvidia/nv-kernel.o ] || [ ! -f target/nvidia/gsp_tu10x.bin ]; then bash tools/build-nvidia.sh; else echo "target/nvidia: built"; fi
  export KELLOS_NVIDIA="$ROOT/target/nvidia/nv-kernel.o"
else
  step "3/5 NVIDIA driver: not linked (--nvidia to add it)"
  unset KELLOS_NVIDIA
fi

if $amdgpu; then
  step "3/5 Linux's amdgpu (tools/build-amdgpu.sh)"
  bash tools/build-amdgpu.sh
  export KELLOS_AMDGPU="$ROOT/target/amdgpu/linux.o"
else
  unset KELLOS_AMDGPU
fi

# ---- 4. the GUI ----
if $gui; then
  step "4/5 kellos-gui ($KELLOS_GUI)"
  if [ ! -d "$KELLOS_GUI" ]; then
    git clone "$GUI_REPO" "$KELLOS_GUI" || die "can't clone $GUI_REPO (it is private: gh auth login, or set KELLOS_GUI_REPO / KELLOS_GUI in kellos.env)"
  fi
  [ -x "$KELLOS_GUI/tools/install-kellos.sh" ] || die "$KELLOS_GUI doesn't look like a kellos-gui checkout (no tools/install-kellos.sh)"
  echo "kellos-gui $(git -C "$KELLOS_GUI" describe --always --dirty 2>/dev/null) (mkusb builds and installs it)"
else
  step "4/5 GUI: left out (--no-gui)"
  mkusb_args+=(--no-gui)
fi

# ---- 5. the boot image ----
step "5/5 kernel, ramdisk, boot image (tools/mkusb.sh)"
$release && mkusb_args+=(--release)
bash tools/mkusb.sh ${mkusb_args[@]+"${mkusb_args[@]}"}
img="$ROOT/target/usb/kellos-usb.img"
[ -f "$img" ] || die "no $img after mkusb"

{
  echo "built:      $(date -u '+%Y-%m-%d %H:%M UTC') on $(uname -n)"
  echo "kellos:     $(git -C "$ROOT" describe --always --dirty 2>/dev/null) ($(git -C "$ROOT" rev-parse --abbrev-ref HEAD 2>/dev/null))"
  $gui && echo "kellos-gui: $(git -C "$KELLOS_GUI" describe --always --dirty 2>/dev/null) ($(git -C "$KELLOS_GUI" rev-parse --abbrev-ref HEAD 2>/dev/null))"
  echo "kernel:     $($release && echo release || echo debug)$($nvidia && echo ', NVIDIA')$($amdgpu && echo ', amdgpu')"
} > "$ROOT/target/usb/BUILD-INFO"
step "done"
cat "$ROOT/target/usb/BUILD-INFO"

if [ -n "$update_disk" ]; then
  step "installing onto $update_disk (tools/install-disk.sh --update)"
  sudo "$ROOT/tools/install-disk.sh" "$update_disk" --update
elif [ -n "$flash" ]; then
  step "writing $flash (tools/flashusb.sh)"
  sudo "$ROOT/tools/flashusb.sh" "$flash"
else
  echo
  echo "Install it:  sudo tools/install-disk.sh /dev/<disk> --update   (an installed Kellos; docs/install.md)"
  echo "             sudo tools/flashusb.sh /dev/<stick>              (a USB stick)"
  echo "Or on Kellos itself, a new kernel only: cargo build, then kellos-install-kernel"
fi
