#!/usr/bin/env bash
# Test a WiFi driver on a real card in this PC, without rebooting: the card is taken from
# Linux and passed through to Kellos in QEMU (VFIO).
#
#   sudo tools/wifi-test/card.sh take 04:00.0       give the card to VFIO, for you
#   tools/wifi-test/card.sh run 04:00.0 [NETWORK]   tests/wifi_card.rs; with a network, joins
#                                                   it (password: KELLOS_WIFI_PASSWORD, the file
#                                                   ~/.config/kellos-wifi-password, or asks)
#   sudo tools/wifi-test/card.sh return 04:00.0     give it back to Linux
#
# Needs an IOMMU, and the card alone in its IOMMU group. `take` also lets the calling
# shell and its parents lock 3 GiB of memory (the guest's is pinned for the card's DMA).
set -euo pipefail
die() { echo "card.sh: $*" >&2; exit 1; }
[ $# -ge 2 ] || { sed -n '2,14s/^# \{0,1\}//p' "$0"; exit 2; }
cmd=$1 slot=${2#0000:}
[[ "$slot" =~ ^[0-9a-f]{2}:[0-9a-f]{2}\.[0-7]$ ]] || die "'$slot' isn't a PCI address like 04:00.0"
dev=/sys/bus/pci/devices/0000:$slot
[ -e "$dev" ] || die "no PCI device $slot"
[[ "$(cat "$dev/class")" == 0x0280* ]] || die "$slot isn't a WiFi card (class $(cat "$dev/class"))"
[ -e "$dev/iommu_group" ] || die "no IOMMU"
[ "$(ls "$dev/iommu_group/devices" | wc -l)" = 1 ] || die "$slot shares its IOMMU group with other devices"
group=$(basename "$(readlink -f "$dev/iommu_group")")

# Move the card to the driver given (empty: whichever wants it).
rebind() {
  echo "$1" > "$dev/driver_override"
  [ -e "$dev/driver" ] && echo "0000:$slot" > "$dev/driver/unbind"
  echo "0000:$slot" > /sys/bus/pci/drivers_probe
}

case "$cmd" in
  take)
    [ "$(id -u)" = 0 ] && [ -n "${SUDO_UID:-}" ] || die "run this with sudo"
    modprobe vfio-pci
    rebind vfio-pci
    [ "$(basename "$(readlink -f "$dev/driver")")" = vfio-pci ] || die "vfio-pci didn't take the card"
    for _ in $(seq 20); do [ -e "/dev/vfio/$group" ] && break; sleep 0.1; done
    chown "$SUDO_UID" "/dev/vfio/$group"
    p=$$
    while p=$(awk '/^PPid:/ { print $2 }' "/proc/$p/status") && [ "$p" -gt 1 ]; do
      [ "$(stat -c %u "/proc/$p")" = "$SUDO_UID" ] && prlimit --pid "$p" --memlock=$((3 << 30))
    done
    echo "card.sh: $slot is ready (/dev/vfio/$group)" ;;
  return)
    [ "$(id -u)" = 0 ] || die "run this with sudo"
    rebind ""
    echo "card.sh: $slot is back with $(basename "$(readlink -f "$dev/driver" || echo "no driver")")" ;;
  run)
    [ -w "/dev/vfio/$group" ] || die "take the card first: sudo $0 take $slot"
    cd "$(dirname "$0")/../.."
    export PATH="$PATH:/sbin:/usr/sbin"
    tools/wifi-test/quiet.py "0000:$slot" "$group" # the last guest may have left it on
    umask 077 # the password goes on the ramdisk
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    truncate -s 4M "$tmp/disk.img"
    mkfs.ext2 -q -F -b 1024 -I 128 -O ^dir_index "$tmp/disk.img"
    {
      echo "mkdir /lib"; echo "mkdir /lib/firmware"
      fws=$(sed -n 's/^const FIRMWARE: &str = "\(.*\)";$/\1/p' -- $(find src/drivers/net/wifi -name '*.rs'))
      for d in $(dirname $fws | sort -u); do echo "mkdir /lib/firmware/$d"; done
      for f in $fws; do [ -f "/lib/firmware/$f" ] && echo "write $(readlink -f "/lib/firmware/$f") /lib/firmware/$f"; done
      if [ $# -ge 3 ]; then
        pwfile=${XDG_CONFIG_HOME:-$HOME/.config}/kellos-wifi-password
        [ -n "${KELLOS_WIFI_PASSWORD+x}" ] || ! [ -f "$pwfile" ] || KELLOS_WIFI_PASSWORD=$(head -n1 "$pwfile")
        [ -n "${KELLOS_WIFI_PASSWORD+x}" ] || { read -rsp "Password of $3: " KELLOS_WIFI_PASSWORD; echo >&2; }
        printf '%s\t%s\n' "$3" "$KELLOS_WIFI_PASSWORD" > "$tmp/wifi.conf"
        echo "write $tmp/wifi.conf /wifi.conf"
      fi
    } > "$tmp/cmds"
    debugfs -w -f "$tmp/cmds" "$tmp/disk.img" >/dev/null 2>&1
    debugfs -R "ls -p /lib/firmware/$(dirname "${fws%%$'\n'*}")" "$tmp/disk.img" 2>/dev/null | grep -q "\.bin" || die "no firmware for the drivers in /lib/firmware (firmware-realtek)"
    KELLOS_RAMDISK="$tmp/disk.img" KELLOS_QEMU_EXTRA="-device vfio-pci,host=$slot ${KELLOS_QEMU_EXTRA:-}" cargo test --test wifi_card ;;
  *) die "unknown command '$cmd'" ;;
esac
