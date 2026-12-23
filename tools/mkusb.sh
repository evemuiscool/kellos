#!/usr/bin/env bash
# Build a bootable USB image for real hardware:
#
#   target/usb/kellos-usb.img   GPT disk: a FAT EFI system partition holding
#                                \EFI\BOOT\BOOTX64.EFI (bootloader 0.11), the kernel and
#                                the ramdisk (a fresh disk, tools/mkdisk.sh: /disk on the machine),
#                                and a 16 MiB KELLOS-LOG partition the kernel writes its
#                                log to (the last 8 boots; src/logdisk.rs). Read it back
#                                on Linux with: sudo tools/usblog.py
#
#   tools/mkusb.sh [--netconsole IP:PORT] [--release] [--no-gui] [--toolchain] [--no-packages]
#
# By default the ramdisk also gets:
#   - glibc, 64- and 32-bit, for Debian's programs (tools/install-glibc.sh and
#     install-glibc32.sh --runtime). No i386 libraries on this host: an error.
#   - the GUI (compositor, terminal, editor, file manager, wlbridge) from the kellos-gui
#     tree (KELLOS_GUI, default ../kellos-gui) by its tools/install-kellos.sh, which
#     makes Kellos boot into the GUI (/disk/etc/profile.d/gui.sh). Not found: a warning.
# --no-gui leaves the GUI out.
#
# Too big for a ramdisk, and so fetched into target/usb/packages for the data partition of
# an installed Kellos (tools/install-disk.sh): the package `steam`, which is Steam's
# launcher and all that Steam needs (tools/fetch-packages.sh). --no-packages: not those.
#
# --toolchain also puts the native Rust toolchain in the ramdisk, at /disk/rust
# (tools/install-kellos-toolchain.sh, KELLOS_TOOLCHAIN_DIST). That's ~0.7 GiB more,
# in RAM on every boot and too big for install-disk.sh's 1 GiB EFI partition: an
# installed Kellos gets it on its data partition instead (/opt/rust, install-disk.sh).
#
# With KELLOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o in the environment the kernel has
# the NVIDIA driver, and the ramdisk gets its GSP firmware under /lib/firmware.
#
# With KELLOS_AMDGPU=$PWD/target/amdgpu/linux.o (tools/build-amdgpu.sh) it has Linux's
# amdgpu, and the ramdisk gets the AMD firmware of this host: Debian's firmware-amd-graphics,
# or any directory of amdgpu .bin files given as KELLOS_AMDGPU_FW. ~90 MiB.
#
# --netconsole writes /etc/netconsole.conf into the ramdisk (disk.img itself is
# not touched), so the kernel log goes out as UDP once DHCP is up. On the receiving
# machine: `nc -klu PORT` (or socat -u UDP-RECV:PORT -).
#
# This script only writes image files. To put the image on a stick, find the stick's
# device with `lsblk` and run tools/flashusb.sh, which keeps (or makes) the stick's
# KELLOS-DATA partition, the persistent /root:
#   sudo tools/flashusb.sh /dev/sdX
# (A plain dd of the image works too, but drops the data partition from the table.)
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. "$ROOT/tools/lib/config.sh" "$ROOT"
netconsole="" profile=debug cargo_flags=() gui=true toolchain=false packages=true
while [ $# -gt 0 ]; do
  case "$1" in
    --netconsole) netconsole="$2"; shift 2 ;;
    --release) profile=release; cargo_flags+=(--release); shift ;;
    --no-gui) gui=false; shift ;;
    --toolchain) toolchain=true; shift ;;
    --no-packages) packages=false; shift ;;
    -h|--help) sed -n '2,45p' "$0"; exit 0 ;;
    *) echo "mkusb: unknown argument $1" >&2; exit 1 ;;
  esac
done
if [ -n "$netconsole" ] && ! [[ "$netconsole" =~ ^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+:[0-9]+$ ]]; then
  echo "mkusb: --netconsole wants IP:PORT, got '$netconsole'" >&2; exit 1
fi

cargo build "${cargo_flags[@]}"   # also (re)creates disk.img if it's missing (build.rs)
kernel="$ROOT/target/x86_64-kellos/$profile/kellos"
out="${KELLOS_USB_OUT:-$ROOT/target/usb}"   # (tests build theirs elsewhere)
mkdir -p "$out"

# The ramdisk: a fresh disk (tools/mkdisk.sh), with what's added below. Not disk.img:
# that's the QEMU development disk, which collects whatever was tried on it (Firefox put
# it over a 1 GiB EFI partition). KELLOS_RAMDISK_FROM=disk.img copies that instead.
rm -f "$out/ramdisk.img"
if [ -n "${KELLOS_RAMDISK_FROM:-}" ]; then
  cp "$KELLOS_RAMDISK_FROM" "$out/ramdisk.img"
else
  bash "$ROOT/tools/mkdisk.sh" "$out/ramdisk.img" kellos >/dev/null || { echo "mkusb: can't make the ramdisk (tools/mkdisk.sh)" >&2; exit 1; }
fi
# Make sure the ramdisk has MiB free (debugfs writes don't grow it).
ramdisk_room() { # MiB
  local img="$out/ramdisk.img" free
  free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 + 0 }') \
         * $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 + 0 }') ))
  [ "$free" -ge $(( $1 << 20 )) ] && return 0
  e2fsck -fy "$img" >/dev/null 2>&1 || true
  truncate -s $(( $(stat -c %s "$img") + ($1 << 20) - free + (16 << 20) )) "$img"
  resize2fs -f "$img" >/dev/null 2>&1
}
# glibc for Debian's programs of both word sizes.
bash "$ROOT/tools/install-glibc.sh" "$out/ramdisk.img"
bash "$ROOT/tools/install-glibc32.sh" --runtime "$out/ramdisk.img"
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

# NVIDIA's GSP firmware, for a kernel built with KELLOS_NVIDIA: rm_init_adapter asks for
# nvidia/<version>/gsp_*.bin, looked up in /lib/firmware then /disk/lib/firmware (this
# ramdisk). Copied from target/nvidia (tools/build-nvidia.sh).
if [ -n "${KELLOS_NVIDIA:-}" ]; then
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
  ramdisk_room 64
  shopt -s nullglob
  fws=("$ROOT"/target/nvidia/gsp_*.bin "$ROOT"/target/nvidia/ucodes_*.bin)
  shopt -u nullglob
  fws+=("$ROOT/third_party/nvidia/LICENSE.firmware")   # it has to come with the files
  [ ${#fws[@]} -gt 1 ] || { echo "mkusb: no firmware in target/nvidia (run tools/build-nvidia.sh)" >&2; exit 1; }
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
  # (tools/install-nvidia-smi.sh). Run it with KELLOS_STRACE=1 to log its syscalls.
  if NVIDIA_DEB_DIR="${NVIDIA_DEB_DIR:-}" bash -c 'd=${NVIDIA_DEB_DIR:-$(ls -d /var/cuda-repo-*-local 2>/dev/null | head -1)}; [ -f "$d/libnvidia-ml1_'"$ver"'-1_amd64.deb" ]'; then
    bash "$ROOT/tools/install-nvidia-smi.sh" "$out/ramdisk.img"
    # libcuda + user/cuda/cudatest (needs nvcc), for a kernel with nvidia-uvm.
    if [ -n "${KELLOS_NVIDIA_UVM:-}" ]; then
      bash "$ROOT/tools/install-cuda.sh" "$out/ramdisk.img" || echo "mkusb: no CUDA on the ramdisk (see above)"
    fi
    # NVIDIA's Vulkan driver + loader, vulkaninfo, vkcube, vkdisplay (tools/install-vulkan.sh).
    bash "$ROOT/tools/install-vulkan.sh" "$out/ramdisk.img" || echo "mkusb: no Vulkan on the ramdisk (see above)"
  else
    echo "mkusb: no NVIDIA $ver .debs (NVIDIA_DEB_DIR): ramdisk without nvidia-smi"
  fi
fi

# AMD's firmware (redistributable, with its licence), for a kernel built with KELLOS_AMDGPU.
if [ -n "${KELLOS_AMDGPU:-}" ]; then
  amdfw="${KELLOS_AMDGPU_FW:-/lib/firmware/amdgpu}"
  shopt -s nullglob; fws=("$amdfw"/*.bin); shopt -u nullglob
  [ ${#fws[@]} -gt 0 ] || { echo "mkusb: no amdgpu firmware (*.bin) in $amdfw: install firmware-amd-graphics, or set KELLOS_AMDGPU_FW" >&2; exit 1; }
  ramdisk_room $(( $(du -cLm "${fws[@]}" | tail -1 | cut -f1) + 16 ))
  for d in /lib /lib/firmware /lib/firmware/amdgpu; do
    debugfs -R "stat $d" "$out/ramdisk.img" 2>/dev/null | grep -q "Type: directory" ||
      debugfs -w -R "mkdir $d" "$out/ramdisk.img" >/dev/null 2>&1
  done
  for fw in "${fws[@]}"; do echo "write $(readlink -f "$fw") /lib/firmware/amdgpu/$(basename "$fw")"; done > "$out/amdfw.cmd"
  for lic in "$amdfw"/LICENSE* /usr/share/doc/firmware-amd-graphics/copyright; do
    if [ -f "$lic" ]; then echo "write $lic /lib/firmware/amdgpu/LICENSE" >> "$out/amdfw.cmd"; break; fi
  done
  debugfs -w -f "$out/amdfw.cmd" "$out/ramdisk.img" >/dev/null 2>&1
  e2fsck -fn "$out/ramdisk.img" >/dev/null 2>&1 || { echo "mkusb: ramdisk fails fsck after writing amdgpu firmware" >&2; exit 1; }
  # Check the bytes made it.
  rm -rf "$out/fwcheck"; mkdir "$out/fwcheck"
  debugfs -R "rdump /lib/firmware/amdgpu $out/fwcheck" "$out/ramdisk.img" >/dev/null 2>&1
  for fw in "${fws[@]}"; do
    cmp -s "$fw" "$out/fwcheck/amdgpu/$(basename "$fw")" || { echo "mkusb: $(basename "$fw") did not copy into the ramdisk" >&2; exit 1; }
  done
  rm -rf "$out/fwcheck" "$out/amdfw.cmd"
  echo "firmware: ${#fws[@]} amdgpu files in /disk/lib/firmware/amdgpu on the ramdisk"
fi

# WiFi cards' firmware (redistributable, with its licence): what src/drivers/net/wifi asks
# for, from the host's /lib/firmware or KELLOS_WIFI_FW. Their licences are those of Debian's
# packages (firmware-realtek, firmware-iwlwifi); KELLOS_WIFI_LICENCE: one for all instead.
wififw="${KELLOS_WIFI_FW:-/lib/firmware}"
fws=()
licences=()
for fw in $(sed -n 's/^const FIRMWARE[A-Z0-9_]*: &str = "\(.*\)";$/\1/p' -- $(find "$ROOT/src/drivers/net/wifi" -name '*.rs')); do
  case "$fw" in iwlwifi-*) package=iwlwifi ;; *) package=realtek ;; esac
  licence="${KELLOS_WIFI_LICENCE:-/usr/share/doc/firmware-$package/copyright}"
  if [ ! -f "$wififw/$fw" ]; then echo "mkusb: no $wififw/$fw (firmware-$package): that WiFi card won't work" >&2; continue; fi
  if [ ! -f "$licence" ]; then echo "mkusb: no $licence (KELLOS_WIFI_LICENCE), which has to come with $fw: left out" >&2; continue; fi
  fws+=("$fw")
  case " ${licences[*]} " in *" $package:$licence "*) ;; *) licences+=("$package:$licence") ;; esac
done
if [ ${#fws[@]} -gt 0 ]; then
  ramdisk_room $(( $(cd "$wififw" && du -cLm "${fws[@]}" | tail -1 | cut -f1) + 4 ))
  for d in /lib /lib/firmware $(dirname "${fws[@]}" | sort -u | sed 's|^|/lib/firmware/|'); do
    debugfs -R "stat $d" "$out/ramdisk.img" 2>/dev/null | grep -q "Type: directory" ||
      debugfs -w -R "mkdir $d" "$out/ramdisk.img" >/dev/null 2>&1
  done
  for fw in "${fws[@]}" ; do
    debugfs -w -R "rm /lib/firmware/$fw" "$out/ramdisk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write $(readlink -f "$wififw/$fw") /lib/firmware/$fw" "$out/ramdisk.img" >/dev/null 2>&1
    debugfs -R "dump /lib/firmware/$fw $out/fwcheck.bin" "$out/ramdisk.img" >/dev/null 2>&1
    cmp -s "$wififw/$fw" "$out/fwcheck.bin" || { echo "mkusb: $fw did not copy into the ramdisk" >&2; exit 1; }
  done
  for l in "${licences[@]}"; do
    to="/lib/firmware/LICENCE.${l%%:*}"
    debugfs -w -R "rm $to" "$out/ramdisk.img" >/dev/null 2>&1 || true
    debugfs -w -R "write ${l#*:} $to" "$out/ramdisk.img" >/dev/null 2>&1
    debugfs -R "dump $to $out/fwcheck.bin" "$out/ramdisk.img" >/dev/null 2>&1
    cmp -s "${l#*:}" "$out/fwcheck.bin" || { echo "mkusb: the licence ${l#*:} did not copy into the ramdisk" >&2; exit 1; }
  done
  rm -f "$out/fwcheck.bin"
  e2fsck -fn "$out/ramdisk.img" >/dev/null 2>&1 || { echo "mkusb: ramdisk fails fsck after writing WiFi firmware" >&2; exit 1; }
  echo "firmware: ${fws[*]} in /disk/lib/firmware on the ramdisk"
fi

# The GUI (a dynamic glibc program), by its own installer, which also makes Kellos boot
# into it.
if $gui; then
  gui_dir="$KELLOS_GUI"
  if [ -x "$gui_dir/tools/install-kellos.sh" ]; then
    ramdisk_room 96   # install-kellos.sh writes with debugfs and doesn't grow the image
    bash "$gui_dir/tools/install-kellos.sh" "$out/ramdisk.img" | sed 's/^install-kellos: /gui: /'
    # The taskbar's Firefox entry (it lists /disk/gui's programs). Firefox itself is on
    # the data partition (tools/install-disk.sh, or tools/install-firefox.sh --data).
    ff_launcher="$out/gui-firefox"
    cat > "$ff_launcher" <<'SH'
#!/bin/sh
# The taskbar's Firefox: /opt/firefox on the data partition (tools/install-firefox.sh --data).
[ -x /opt/firefox/bin/firefox ] && exec /opt/firefox/bin/firefox "$@"
echo "firefox: not installed (/opt/firefox): sudo tools/install-firefox.sh --data <KELLOS-DATA partition>" >&2
exit 1
SH
    debugfs -w -R "rm /gui/firefox" "$out/ramdisk.img" >/dev/null 2>&1 || true
    printf 'write %s /gui/firefox\nsif /gui/firefox mode 0100755\n' "$ff_launcher" \
      | debugfs -w -f - "$out/ramdisk.img" >/dev/null 2>&1
    debugfs -R "stat /gui/firefox" "$out/ramdisk.img" 2>/dev/null | grep -q '^Inode:' \
      || { echo "mkusb: can't write /gui/firefox into the ramdisk" >&2; exit 1; }
    # Steam's, too: the package `steam` is on the data partition (tools/install-packages.sh).
    cat > "$ff_launcher" <<'SH'
#!/bin/sh
[ -x /opt/steam/bin/steam ] && exec /opt/steam/bin/steam "$@"
echo "steam: not installed: kpkg install steam" >&2
exit 1
SH
    debugfs -w -R "rm /gui/steam" "$out/ramdisk.img" >/dev/null 2>&1 || true
    printf 'write %s /gui/steam\nsif /gui/steam mode 0100755\n' "$ff_launcher" \
      | debugfs -w -f - "$out/ramdisk.img" >/dev/null 2>&1
    debugfs -R "stat /gui/steam" "$out/ramdisk.img" 2>/dev/null | grep -q '^Inode:' \
      || { echo "mkusb: can't write /gui/steam into the ramdisk" >&2; exit 1; }
    rm -f "$ff_launcher"
  else
    echo "mkusb: no GUI tree at $gui_dir (KELLOS_GUI): ramdisk without the GUI" >&2
  fi
fi

# The native Rust toolchain at /disk/rust (PATH and CARGO_HOME from
# /disk/etc/profile.d/kellos-toolchain.sh).
if $toolchain; then
  dist="$KELLOS_TOOLCHAIN_DIST"
  if ls "$dist"/rustc-*-x86_64-unknown-kellos.tar.xz >/dev/null 2>&1; then
    bash "$ROOT/tools/install-kellos-toolchain.sh" "$out/ramdisk.img" "$dist" | sed 's/^/toolchain: /'
  else
    echo "mkusb: no Kellos toolchain in $dist (KELLOS_TOOLCHAIN_DIST in kellos.env): ramdisk without rustc" >&2
  fi
fi

# For the data partition. An older image's must not stay beside this one.
if $packages; then
  bash "$ROOT/tools/fetch-packages.sh" "$out/packages"
else
  rm -rf "$out/packages"
fi

# Built from outside the kernel tree (see tools/runner.sh).
ib="$ROOT/target/image-builder/release/image-builder"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/tools/image-builder/Cargo.toml" \
    --target-dir "$ROOT/target/image-builder" )
"$ib" "$kernel" --uefi "$out/kellos-usb.img" --ramdisk "$out/ramdisk.img"
rm -f "$out/netconsole.conf"

# The log partition: grow the image, move the backup GPT to the new end, append it.
# Type 20F8B975-... is ours (block::GUID_KELLOS_LOG); the kernel writes nothing else.
img="$out/kellos-usb.img"
truncate -s +17M "$img"
sfdisk -q --relocate gpt-bak-std "$img"
echo 'size=16MiB, type=20F8B975-F1C5-438A-8C6F-F1ED4FC691A0, name="KELLOS-LOG"' | sfdisk -q --append "$img"
echo
echo "USB image: $out/kellos-usb.img ($(du -h --apparent-size "$out/kellos-usb.img" | cut -f1))"
sfdisk -l "$out/kellos-usb.img" 2>/dev/null | sed -n '/^Device/,$p'
echo
echo "Write it to a stick (check the device with lsblk first), keeping its /root data partition:"
echo "  sudo tools/flashusb.sh /dev/sdX"
echo "After booting kellos from it, plug it back in here and read the log with:"
echo "  sudo tools/usblog.py            (newest boot; --list, --all, --boot N)"
