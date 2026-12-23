#!/usr/bin/env bash
# Build the Kellos installer: a USB stick image that boots Kellos into the "Install
# Kellos" window (kellos-gui's installer app), which installs Kellos onto an internal
# disk with kellos-install, shrinking another system's ext4 partition if asked.
#
#   tools/mkinstaller.sh [--release] [--no-toolchain] [--no-firefox] [--no-git]
#                        [--no-claude] [--claude-login] [--no-packages]
#   -> target/installer/kellos-installer.img
#
# The stick (GPT):
#   1  EFI system   bootloader, kernel, and the installer's ramdisk: the normal one plus
#                   /etc/kellos-installer (which lets kellos-install unlock a disk) and
#                   the installer window started at login
#   2  KELLOS-LOG   the kernel log, as on every Kellos stick (tools/usblog.py)
#   3  KELLOS-INSTALL  ext2 (read-only on Kellos): what gets installed
#        boot/      the EFI partition's files for the installed system (its ramdisk
#                   without the installer marker)
#        data.img   the data partition, prepared here: /opt/rust (the native Rust
#                   toolchain, KELLOS_TOOLCHAIN_DIST), /opt/firefox (the host's Firefox
#                   ESR), git and Claude Code (the host's), as tools/install-disk.sh
#                   would put them, and the package `steam` with all it needs
#                   (tools/install-packages.sh); built small and grown to fill the partition
#        manifest   what is in it
#
# --claude-login copies your Claude Code login (~/.claude.json, ~/.claude) onto the
# stick, so Kellos starts logged in: anyone with the stick has it. Off by default.
#
# Write it to a stick (this erases the stick; check the device with lsblk first):
#   sudo dd if=target/installer/kellos-installer.img of=/dev/sdX bs=4M conv=fsync status=progress
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. "$ROOT/tools/lib/config.sh" "$ROOT"
. "$ROOT/tools/lib/kellos-esp.sh"

mkusb_args=() toolchain=true firefox=true git=true claude=true claude_login=false packages=true
while [ $# -gt 0 ]; do
  case "$1" in
    --release) mkusb_args+=(--release); shift ;;
    --no-toolchain) toolchain=false; shift ;;
    --no-firefox) firefox=false; shift ;;
    --no-git) git=false; shift ;;
    --no-claude) claude=false; shift ;;
    --no-packages) packages=false; mkusb_args+=(--no-packages); shift ;;
    --claude-login) claude_login=true; shift ;;
    -h|--help) sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "mkinstaller: unknown option $1" >&2; exit 2 ;;
  esac
done
die() { echo "mkinstaller: $*" >&2; exit 1; }
step() { printf '\n\033[1m== %s\033[0m\n' "$*"; }
kellos_mtools

out="$ROOT/target/installer"
pl="$out/payload"
rm -rf "$out"; mkdir -p "$pl/boot"

# ---- the installed system's boot image ----
step "the boot image (tools/mkusb.sh)"
bash tools/mkusb.sh ${mkusb_args[@]+"${mkusb_args[@]}"} | tail -3
esp_extract "$ROOT/target/usb/kellos-usb.img" "$pl/boot" || die "can't read the boot image's EFI partition"
debugfs -R "stat /etc/kellos-installer" "$pl/boot/ramdisk" 2>/dev/null | grep -q '^Inode:' && die "the normal ramdisk has the installer marker"

# ---- the data partition ----
step "the data partition (data.img)"
img="$pl/data.img"
truncate -s 8G "$img"
mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA "$img"
manifest=("Kellos installer, built $(date -u '+%Y-%m-%d %H:%M UTC')"
          "kellos $(git describe --always --dirty 2>/dev/null || echo '?')"
          "kellos-gui $(git -C "$KELLOS_GUI" describe --always --dirty 2>/dev/null || echo '?')")
if $toolchain; then
  ls "$KELLOS_TOOLCHAIN_DIST"/rustc-*-x86_64-unknown-kellos.tar.xz >/dev/null 2>&1 \
    || die "no Kellos Rust toolchain in $KELLOS_TOOLCHAIN_DIST (mount the drive it is on, set KELLOS_TOOLCHAIN_DIST in kellos.env, or --no-toolchain)"
  bash tools/install-kellos-toolchain.sh --data "$img" --offset 0 "$KELLOS_TOOLCHAIN_DIST" | sed 's/^/rust: /'
  manifest+=("rust: /opt/rust ($(basename "$(ls "$KELLOS_TOOLCHAIN_DIST"/rustc-*-x86_64-unknown-kellos.tar.xz | head -1)" .tar.xz))")
fi
if $firefox; then
  [ -x /usr/lib/firefox-esr/firefox-esr ] || die "no Firefox ESR on this host (sudo apt install firefox-esr, or --no-firefox)"
  bash tools/install-firefox.sh --data "$img" --offset 0 | sed 's/^install-firefox: //; s/^/firefox: /'
  manifest+=("firefox: /opt/firefox ($( (/usr/lib/firefox-esr/firefox-esr --version 2>/dev/null || echo ESR) | head -1))")
fi
if $git; then
  bash tools/install-git.sh --image "$img" | sed 's/^/git: /'
  manifest+=("git: $(git --version)")
fi
if $claude; then
  la=(); $claude_login && la=(--with-login)
  bash tools/install-claude.sh --image "$img" ${la[@]+"${la[@]}"} | sed 's/^/claude: /'
  manifest+=("claude: $( (claude --version 2>/dev/null || echo installed) | head -1)$($claude_login && echo ', with login' || true)")
fi
if $packages; then
  bash tools/install-packages.sh --data "$img" --offset 0 "$ROOT/target/usb/packages" | sed 's/^/packages: /'
  manifest+=("packages: $(cd "$ROOT/target/usb/packages" && printf '%s ' *.kpkg | sed 's/\.kpkg//g')")
fi
e2fsck -fy "$img" >/dev/null 2>&1 || true
e2fsck -fn "$img" >/dev/null 2>&1 || die "data.img fails e2fsck"
# As small as it goes, plus 256 MiB: kellos-install grows it to fill the partition.
resize2fs -M "$img" >/dev/null 2>&1
blocks=$(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block count/ { print $2 + 0 }')
resize2fs "$img" $(( blocks + 65536 )) >/dev/null 2>&1
truncate -s $(( (blocks + 65536) * 4096 )) "$img"
e2fsck -fn "$img" >/dev/null 2>&1 || die "data.img fails e2fsck after shrinking"
echo "data.img: $(( $(stat -c %s "$img") >> 20 )) MiB"
printf '%s\n' "${manifest[@]}" > "$pl/manifest"

# ---- the installer's ramdisk ----
step "the installer's ramdisk"
rd="$out/installer-ramdisk.img"
cp "$pl/boot/ramdisk" "$rd"
free=$(( $(dumpe2fs -h "$rd" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 + 0 }') * $(dumpe2fs -h "$rd" 2>/dev/null | awk -F: '/^Block size/ { print $2 + 0 }') ))
if [ "$free" -lt $((32 << 20)) ]; then
  e2fsck -fy "$rd" >/dev/null 2>&1 || true
  truncate -s $(( $(stat -c %s "$rd") + (48 << 20) )) "$rd"
  resize2fs -f "$rd" >/dev/null 2>&1
fi
inst_bin="$KELLOS_GUI/target/kellos/bin/installer"
[ -x "$inst_bin" ] || die "no $inst_bin (kellos-gui's tools/build-kellos.sh builds it; mkusb runs that)"
echo "This boot image is the Kellos installer: kellos-install may unlock a disk." > "$out/marker"
cat > "$out/gui.sh" <<'SH'
# The Kellos installer: start the GUI with the installer window (Ctrl+Alt+T: a terminal,
# where kellos-install works too). Installed by tools/mkinstaller.sh.
gui() { /disk/gui/compositor --exec /disk/gui/installer "$@" 2>/tmp/gui.log; echo "gui: exited (log: /tmp/gui.log; \`gui\` starts it again; or run kellos-install)"; }
if [ -z "$GUI_SOCKET" ] && [ ! -e /tmp/.gui-autostarted ] && [ -x /disk/gui/compositor ]; then
    : > /tmp/.gui-autostarted
    gui
fi
SH
for d in /etc /etc/profile.d /gui; do
  debugfs -R "stat $d" "$rd" 2>/dev/null | grep -q "Type: directory" || debugfs -w -R "mkdir $d" "$rd" >/dev/null 2>&1
done
debugfs -w -f - "$rd" >/dev/null 2>&1 <<CMDS
rm /etc/kellos-installer
write $out/marker /etc/kellos-installer
rm /etc/profile.d/gui.sh
write $out/gui.sh /etc/profile.d/gui.sh
rm /gui/installer
write $inst_bin /gui/installer
sif /gui/installer mode 0100755
CMDS
for f in /etc/kellos-installer /etc/profile.d/gui.sh /gui/installer; do
  debugfs -R "stat $f" "$rd" 2>/dev/null | grep -q '^Inode:' || die "couldn't write $f into the installer's ramdisk"
done
e2fsck -fn "$rd" >/dev/null 2>&1 || die "the installer's ramdisk fails e2fsck"
rm -f "$out/marker" "$out/gui.sh"

# ---- the stick ----
step "the stick image"
kernel="$pl/boot/kernel-x86_64"
ib="$ROOT/target/image-builder/release/image-builder"
[ -x "$ib" ] || die "no $ib (mkusb builds it)"
stick="$out/kellos-installer.img"
"$ib" "$kernel" --uefi "$stick" --ramdisk "$rd"
pimg="$out/payload.img"
psize=$(( $(du -sk --apparent-size "$pl" | cut -f1) * 1024 * 11 / 10 + (64 << 20) ))
truncate -s "$psize" "$pimg"
mke2fs -q -F -t ext2 -b 4096 -m 0 -L KELLOS-INSTALL -d "$pl" "$pimg"
e2fsck -fn "$pimg" >/dev/null 2>&1 || die "the payload partition fails e2fsck"
truncate -s +$(( 17 + (psize >> 20) + 2 ))M "$stick"
sfdisk -q --relocate gpt-bak-std "$stick"
echo 'size=16MiB, type=20F8B975-F1C5-438A-8C6F-F1ED4FC691A0, name="KELLOS-LOG"' | sfdisk -q --append "$stick"
echo "size=$(( psize / 512 )), type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name=\"KELLOS-INSTALL\"" | sfdisk -q --append "$stick"
start=$(sfdisk -J "$stick" | python3 -I -c 'import json,sys; print([p["start"] for p in json.load(sys.stdin)["partitiontable"]["partitions"] if p.get("name") == "KELLOS-INSTALL"][0])')
dd if="$pimg" of="$stick" bs=4M seek=$(( start * 512 )) oflag=seek_bytes conv=notrunc,sparse status=none
rm -f "$pimg" "$rd"
rm -rf "$pl"

step "done"
sfdisk -l "$stick" 2>/dev/null | sed -n '/^Device/,$p'
echo
echo "Installer: $stick ($(du -h --apparent-size "$stick" | cut -f1))"
printf '  %s\n' "${manifest[@]}"
echo
echo "Write it to a stick (erases it; check the device with lsblk):"
echo "  sudo dd if=$stick of=/dev/sdX bs=4M conv=fsync status=progress"
echo "Boot it (firmware boot menu: the stick's UEFI entry), follow the window, restart,"
echo "and pick the internal disk's UEFI entry."
