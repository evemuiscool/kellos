#!/usr/bin/env bash
# Build a bootable USB image for real hardware:
#
#   target/usb/rust-os-usb.img   GPT disk: a FAT EFI system partition holding
#                                \EFI\BOOT\BOOTX64.EFI (bootloader 0.11), the kernel and
#                                the ramdisk (a copy of disk.img: /disk on the machine),
#                                and a 16 MiB RUSTOS-LOG partition the kernel writes its
#                                log to (the last 8 boots; src/logdisk.rs). Read it back
#                                on Linux with: sudo tools/usblog.py
#
#   tools/mkusb.sh [--netconsole IP:PORT] [--release]
#
# With RUSTOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o in the environment the kernel has
# the NVIDIA driver, and the ramdisk gets its GSP firmware under /lib/firmware.
#
# --netconsole writes /etc/netconsole.conf into the ramdisk copy (disk.img itself is
# not touched), so the kernel log goes out as UDP once DHCP is up. On the receiving
# machine: `nc -klu PORT` (or socat -u UDP-RECV:PORT -).
#
# This script only writes image files. To put the image on a stick, find the stick's
# device with `lsblk` and run tools/flashusb.sh, which keeps (or makes) the stick's
# RUSTOS-DATA partition, the persistent /root:
#   sudo tools/flashusb.sh /dev/sdX
# (A plain dd of the image works too, but drops the data partition from the table.)
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
netconsole="" profile=debug cargo_flags=()
while [ $# -gt 0 ]; do
  case "$1" in
    --netconsole) netconsole="$2"; shift 2 ;;
    --release) profile=release; cargo_flags+=(--release); shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "mkusb: unknown argument $1" >&2; exit 1 ;;
  esac
done
if [ -n "$netconsole" ] && ! [[ "$netconsole" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+:[0-9]+$ ]]; then
  echo "mkusb: --netconsole wants IP:PORT, got '$netconsole'" >&2; exit 1
fi

cargo build "${cargo_flags[@]}"   # also (re)creates disk.img if it's missing (build.rs)
kernel="$ROOT/target/x86_64-rust_os/$profile/rust-os"
out="$ROOT/target/usb"
mkdir -p "$out"

# The ramdisk: a copy of disk.img, so the stick boots with the same /disk.
cp disk.img "$out/ramdisk.img"
if [ -n "$netconsole" ]; then
  printf '%s\n' "$netconsole" > "$out/netconsole.conf"
  # debugfs's mkdir on an existing directory corrupts nothing but fails; only make /etc
  # when it isn't there.
  if ! debugfs -R "stat /etc" "$out/ramdisk.img" 2>/dev/null | grep -q "Type: directory"; then
    debugfs -w -R "mkdir /etc" "$out/ramdisk.img" >/dev/null 2>&1
  fi
  debugfs -w -R "rm /etc/netconsole.conf" "$out/ramdisk.img" >/dev/null 2>&1 || true
  debugfs -w -R "write $out/netconsole.conf /etc/netconsole.conf" "$out/ramdisk.img" >/dev/null 2>&1
  e2fsck -fn "$out/ramdisk.img" >/dev/null 2>&1 || { echo "mkusb: ramdisk fails fsck after writing netconsole.conf" >&2; exit 1; }
  echo "netconsole: $netconsole (in /etc/netconsole.conf on the ramdisk)"
fi

# NVIDIA's GSP firmware, for a kernel built with RUSTOS_NVIDIA: rm_init_adapter asks for
# nvidia/<version>/gsp_*.bin, looked up in /lib/firmware then /disk/lib/firmware (this
# ramdisk). Copied from target/nvidia (tools/build-nvidia.sh).
if [ -n "${RUSTOS_NVIDIA:-}" ]; then
  ver="$(cat "$ROOT/target/nvidia/VERSION")"
  fwdir="/lib/firmware/nvidia/$ver"
  # One level at a time, each only if missing: debugfs mkdir needs the parent, and
  # never mkdir an existing directory (it has corrupted ext2 here before).
  d=""
  for part in lib firmware nvidia "$ver"; do
    d="$d/$part"
    if ! debugfs -R "stat $d" "$out/ramdisk.img" 2>/dev/null | grep -q "Type: directory"; then
      debugfs -w -R "mkdir $d" "$out/ramdisk.img" >/dev/null 2>&1
    fi
  done
  shopt -s nullglob
  fws=("$ROOT"/target/nvidia/gsp_*.bin "$ROOT"/target/nvidia/ucodes_*.bin)
  shopt -u nullglob
  [ ${#fws[@]} -gt 0 ] || { echo "mkusb: no firmware in target/nvidia (run tools/build-nvidia.sh)" >&2; exit 1; }
  for fw in "${fws[@]}"; do
    debugfs -w -R "rm $fwdir/$(basename "$fw")" "$out/ramdisk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $fw $fwdir/$(basename "$fw")" "$out/ramdisk.img" >/dev/null 2>&1
  done
  e2fsck -fn "$out/ramdisk.img" >/dev/null 2>&1 || { echo "mkusb: ramdisk fails fsck after writing firmware" >&2; exit 1; }
  # Check the bytes made it.
  for fw in "${fws[@]}"; do
    debugfs -R "dump $fwdir/$(basename "$fw") $out/fwcheck.bin" "$out/ramdisk.img" >/dev/null 2>&1
    cmp -s "$fw" "$out/fwcheck.bin" || { echo "mkusb: $(basename "$fw") did not copy into the ramdisk" >&2; exit 1; }
  done
  rm -f "$out/fwcheck.bin"
  echo "firmware: ${fws[*]##*/} in /disk$fwdir on the ramdisk"

  # NVIDIA's own nvidia-smi + NVML (glibc programs), when the matching .debs are found
  # (tools/install-nvidia-smi.sh). Run it with RUSTOS_STRACE=1 to log its syscalls.
  if NVIDIA_DEB_DIR="${NVIDIA_DEB_DIR:-}" bash -c 'd=${NVIDIA_DEB_DIR:-$(ls -d /var/cuda-repo-*-local 2>/dev/null | head -1)}; [ -f "$d/libnvidia-ml1_'"$ver"'-1_amd64.deb" ]'; then
    bash "$ROOT/tools/install-glibc.sh" "$out/ramdisk.img"
    bash "$ROOT/tools/install-nvidia-smi.sh" "$out/ramdisk.img"
    # libcuda + user/cuda/cudatest (needs nvcc), for a kernel with nvidia-uvm.
    if [ -n "${RUSTOS_NVIDIA_UVM:-}" ]; then
      bash "$ROOT/tools/install-cuda.sh" "$out/ramdisk.img" || echo "mkusb: no CUDA on the ramdisk (see above)"
    fi
    # NVIDIA's Vulkan driver + loader, vulkaninfo, vkcube, vkdisplay (tools/install-vulkan.sh).
    bash "$ROOT/tools/install-vulkan.sh" "$out/ramdisk.img" || echo "mkusb: no Vulkan on the ramdisk (see above)"
  else
    echo "mkusb: no NVIDIA $ver .debs (NVIDIA_DEB_DIR): ramdisk without nvidia-smi"
  fi
fi

# Built from outside the kernel tree (see tools/runner.sh).
ib="$ROOT/target/image-builder/release/image-builder"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/tools/image-builder/Cargo.toml" \
    --target-dir "$ROOT/target/image-builder" )
"$ib" "$kernel" --uefi "$out/rust-os-usb.img" --ramdisk "$out/ramdisk.img"
rm -f "$out/netconsole.conf"

# The log partition: grow the image, move the backup GPT to the new end, append it.
# Type 20F8B975-... is ours (block::GUID_RUSTOS_LOG); the kernel writes nothing else.
img="$out/rust-os-usb.img"
truncate -s +17M "$img"
sfdisk -q --relocate gpt-bak-std "$img"
echo 'size=16MiB, type=20F8B975-F1C5-438A-8C6F-F1ED4FC691A0, name="RUSTOS-LOG"' | sfdisk -q --append "$img"
echo
echo "USB image: $out/rust-os-usb.img ($(du -h --apparent-size "$out/rust-os-usb.img" | cut -f1))"
sfdisk -l "$out/rust-os-usb.img" 2>/dev/null | sed -n '/^Device/,$p'
echo
echo "Write it to a stick (check the device with lsblk first), keeping its /root data partition:"
echo "  sudo tools/flashusb.sh /dev/sdX"
echo "After booting rust-os from it, plug it back in here and read the log with:"
echo "  sudo tools/usblog.py            (newest boot; --list, --all, --boot N)"
