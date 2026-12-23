#!/usr/bin/env bash
# Install Kellos on a disk next to another OS (dual boot), in free space: two new
# partitions, nothing else on the disk changed. See docs/install.md for the whole
# procedure (backup, shrinking a partition from a live USB, booting it).
#
#   sudo tools/install-disk.sh /dev/nvme0n1 [--esp-size 1G] [--data-size SIZE|rest]
#                              [--dry-run] [--yes] [--backup-dir DIR]
#   sudo tools/install-disk.sh /dev/nvme0n1 --update     (new kernel/ramdisk only)
#
# It makes, in the largest free space on the disk (1 MiB aligned):
#   - an EFI system partition (MBR type 0xef / GPT EF00 named KELLOS-ESP), FAT32
#     labelled KELLOS, holding the boot image: target/usb/kellos-usb.img from
#     tools/mkusb.sh (run that first, as yourself), whose ramdisk gets /etc/kellos-data
#     naming the new data partition;
#   - the data partition (MBR type 0x7f / GPT KELLOS-DATA with Kellos's type GUID), ext3
#     with 4 KiB blocks labelled KELLOS-DATA, mounted at /data on Kellos (/root, /home,
#     /usr/local, /opt, /var, /etc: docs/persistence.md). Default: the rest of the space.
#
# MBR disks: the two new entries are written straight into empty slots of sector 0;
# the boot code (GRUB's), the other entries and every other sector stay as they were.
# GPT disks: sfdisk --append, rehearsed first on a copy of the table. Afterwards the
# boot code, the existing partitions' entries and their first and last MiB are compared
# with before. The first MiB of the disk (and a GPT's last 33 sectors) is saved to
# --backup-dir first (default /var/backups/kellos; for an image file, next to it).
#
# Refused: a partition (not a whole disk), a target partition that's mounted, fewer
# than 2 free MBR slots, too little free space, an existing install (use --update).
# An install stopped after the table was written is finished by running it again.
#
#   --update     rewrite only the EFI partition (new kernel and ramdisk): the data
#                partition is not touched
#   --dry-run    print the plan and stop
#   --yes        don't ask (otherwise you type the disk's name to go ahead)
#   --usb-image  the boot image to install (default target/usb/kellos-usb.img)
#   --no-toolchain  don't put the native Rust toolchain on the data partition. By
#                default it goes there, as /opt/rust (tools/install-kellos-toolchain.sh
#                --data; replaced on --update), when its build is found
#                (KELLOS_TOOLCHAIN_DIST)
#   --no-firefox  don't put Firefox on the data partition. By default the host's Firefox
#                ESR goes there, as /opt/firefox (tools/install-firefox.sh --data;
#                replaced on --update), when the host has it (apt install firefox-esr)
#   --no-packages  don't put the kpkg packages fetched by tools/mkusb.sh on the data
#                partition: `steam`, with all it needs (packages/ beside the boot
#                image; tools/install-packages.sh; upgraded on --update)
#
# TARGET can also be a disk image file (no root needed): how tools/test-install-disk.sh
# tests it.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/tools/lib/kellos-esp.sh"
. "$ROOT/tools/lib/config.sh" "$ROOT"
PLAN="$ROOT/tools/lib/disk-plan.py"
GPT_DATA_TYPE=326B31F5-4C58-4EE9-806B-4EBBC6B98DDC
GPT_ESP_TYPE=C12A7328-F81F-11D2-BA4B-00A0C93EC93B

target="" esp_size=1G data_size=rest dry=false yes=false update=false backup_dir="" toolchain=true firefox=true packages=true
usb_img="$ROOT/target/usb/kellos-usb.img"
while [ $# -gt 0 ]; do
  case "$1" in
    --esp-size) esp_size="$2"; shift 2 ;;
    --data-size) data_size="$2"; shift 2 ;;
    --dry-run) dry=true; shift ;;
    --yes|-y) yes=true; shift ;;
    --update) update=true; shift ;;
    --backup-dir) backup_dir="$2"; shift 2 ;;
    --usb-image) usb_img="$2"; shift 2 ;;
    --no-toolchain) toolchain=false; shift ;;
    --no-firefox) firefox=false; shift ;;
    --no-packages) packages=false; shift ;;
    -h|--help) sed -n '2,47p' "$0"; exit 0 ;;
    -*) echo "install-disk: unknown option $1" >&2; exit 1 ;;
    *) [ -z "$target" ] || { echo "install-disk: one disk only" >&2; exit 1; }; target="$1"; shift ;;
  esac
done
die() { echo "install-disk: $*" >&2; exit 1; }
[ -n "$target" ] || die "which disk? e.g. sudo $0 /dev/nvme0n1 --dry-run (see lsblk)"
[ -e "$target" ] || die "$target: no such disk or file"
target="$(readlink -f "$target")"

# A whole-disk device (as root) or an image file.
if [ -b "$target" ]; then
  image=false
  [ "$(id -u)" = 0 ] || die "run it as root (sudo $0 $target ...)"
  [ "$(lsblk -dno TYPE "$target")" = disk ] || die "$target is not a whole disk (give e.g. /dev/nvme0n1, not a partition)"
  [ -n "$backup_dir" ] || backup_dir=/var/backups/kellos
elif [ -f "$target" ]; then
  image=true
  [ -n "$backup_dir" ] || backup_dir="$(dirname "$target")"
else
  die "$target is neither a block device nor an image file"
fi
[ -f "$usb_img" ] || die "no boot image $usb_img: run tools/mkusb.sh first (as yourself, not root)"
kellos_mtools

to_sectors() { echo $(( $(numfmt --from=iec "$1") / 512 )); }
esp_want=$(to_sectors "$esp_size")
if [ "$data_size" = rest ]; then data_want=rest; else data_want=$(to_sectors "$data_size"); fi

eval "$(python3 -I "$PLAN" plan "$target" "$esp_want" "$data_want")"
[ -z "${ERROR:-}" ] || die "$target: $ERROR"
mib() { echo "$(( $1 >> 11 )) MiB"; }
pname() { # the partition's name as Linux shows it
  if $image; then echo "partition $1"
  else case "$(basename "$target")" in *[0-9]) echo "${target}p$1" ;; *) echo "$target$1" ;; esac; fi
}

# The partitions' device nodes (Linux's view), found by their start sector.
part_node() {
  local start="$1" p
  for p in /sys/block/"$(basename "$target")"/"$(basename "$target")"*; do
    [ "$(cat "$p/start" 2>/dev/null)" = "$start" ] && { echo "/dev/$(basename "$p")"; return 0; }
  done
  return 1
}
mounted() { [ -n "$(lsblk -nro MOUNTPOINTS "$1" 2>/dev/null | grep .)" ] || grep -q "^$1 " /proc/swaps 2>/dev/null; }

case "$STATE" in
  fresh) $update && die "$target has no Kellos install to update" ;;
  installed) $update || die "$target already has Kellos ($(pname "$ESP_NR"), $(pname "$DATA_NR")): --update to install a new kernel and ramdisk; or delete those two partitions to start again (docs/install.md)" ;;
  resume) $update && die "$target's Kellos install was never finished: run without --update to finish it" ;;
esac

echo "Disk:   $target ($LABEL, $(mib "$SECTORS"))$($image || echo "  $(lsblk -dno MODEL "$target" | xargs)")"
echo "Image:  $usb_img"
case "$STATE" in
  fresh)
    echo "Plan:   two NEW partitions in free space; nothing else on the disk changes"
    echo "  EFI   sectors $ESP_START-$((ESP_START + ESP_SIZE - 1)) ($(mib "$ESP_SIZE")), FAT32 \"KELLOS\": bootloader, kernel, ramdisk"
    echo "  data  sectors $DATA_START-$((DATA_START + DATA_SIZE - 1)) ($(mib "$DATA_SIZE")), ext3 \"KELLOS-DATA\": /data on Kellos" ;;
  resume)
    echo "Plan:   finish the install: format $(pname "$ESP_NR") (EFI, $(mib "$ESP_SIZE")) and $(pname "$DATA_NR") (data, $(mib "$DATA_SIZE"))" ;;
  installed)
    echo "Plan:   --update: rewrite $(pname "$ESP_NR") (EFI, $(mib "$ESP_SIZE")) with the new boot image; $(pname "$DATA_NR") (your /data) is not touched" ;;
esac
$dry && { echo "(--dry-run: nothing written)"; exit 0; }

if ! $image && [ "$STATE" != fresh ]; then
  for s in "$ESP_START" "$DATA_START"; do
    n="$(part_node "$s")" || die "Linux has no device for the partition at sector $s (try: partprobe $target)"
    mounted "$n" && die "$n is mounted: unmount it first"
  done
fi
if ! $yes; then
  read -r -p "Type the disk's name ($(basename "$target")) to go ahead: " ans
  [ "$ans" = "$(basename "$target")" ] || die "nothing written"
fi

# What must not change, checksummed now and after.
read -r -a protect <<< "$PROTECT"
sums_before="$(python3 -I "$PLAN" sums "$target" "${protect[@]}")"
check_same() { # regions
  local now was
  now="$(python3 -I "$PLAN" sums "$target" "$@")"
  was="$(grep -F -f <(printf '%s \n' "$@") <<< "$sums_before")"
  [ "$was" = "$now" ] && return 0
  diff <(echo "$was") <(echo "$now") >&2 || true
  die "REGIONS THAT WERE TO STAY THE SAME CHANGED (above: byte offset:length). See docs/install.md, Recovery"
}
tbl_before="$(mktemp)" tbl_after="$(mktemp)"
sfdisk -J "$target" > "$tbl_before"

if [ "$STATE" = fresh ]; then
  mkdir -p "$backup_dir"
  b="$backup_dir/kellos-install-$(basename "$target")-$(date +%Y%m%d-%H%M%S)"
  dd if="$target" of="$b.first-1MiB" bs=512 count=2048 status=none
  [ "$LABEL" = gpt ] && dd if="$target" of="$b.last-33-sectors" bs=512 skip=$((SECTORS - 33)) count=33 status=none
  echo "backup: $b.* (the partition table as it was: docs/install.md, Recovery)"
  if [ "$LABEL" = dos ]; then
    python3 -I "$PLAN" write-mbr "$target" "$SECTOR0_SHA" \
      "$ESP_NR" "$ESP_START" "$ESP_SIZE" ef "$DATA_NR" "$DATA_START" "$DATA_SIZE" 7f
  else
    entries="start=$ESP_START, size=$ESP_SIZE, type=$GPT_ESP_TYPE, name=\"KELLOS-ESP\"
start=$DATA_START, size=$DATA_SIZE, type=$GPT_DATA_TYPE, name=\"KELLOS-DATA\""
    # Rehearse on a copy of the table (a sparse file the disk's size), then for real.
    r="$(mktemp)"; truncate -s $((SECTORS * 512)) "$r"
    dd if="$target" of="$r" bs=512 count=2048 conv=notrunc status=none
    dd if="$target" of="$r" bs=512 skip=$((SECTORS - 33)) seek=$((SECTORS - 33)) count=33 conv=notrunc status=none
    sfdisk -J "$r" > "$r.before"
    echo "$entries" | sfdisk -q --append --no-reread --no-tell-kernel "$r" >/dev/null 2>&1 || { rm -f "$r"*; die "sfdisk refused the new entries (rehearsal): nothing written"; }
    sfdisk -J "$r" > "$r.after"
    python3 -I "$PLAN" same-table "$r.before" "$r.after" || { rm -f "$r"*; die "rehearsal changed existing entries: nothing written"; }
    cmp -s <(head -c 446 "$r") <(head -c 446 "$target") || { rm -f "$r"*; die "rehearsal changed the boot code: nothing written"; }
    rm -f "$r" "$r.before" "$r.after"
    echo "$entries" | sfdisk -q --append --no-reread --no-tell-kernel "$target" >/dev/null
  fi
  ESP_NR="$(sfdisk -J "$target" | python3 -I -c 'import json,sys,re; print([re.search(r"(\d+)$",p["node"]).group(1) for p in json.load(sys.stdin)["partitiontable"]["partitions"] if p["start"]==int(sys.argv[1])][0])' "$ESP_START")"
  DATA_NR="$(sfdisk -J "$target" | python3 -I -c 'import json,sys,re; print([re.search(r"(\d+)$",p["node"]).group(1) for p in json.load(sys.stdin)["partitiontable"]["partitions"] if p["start"]==int(sys.argv[1])][0])' "$DATA_START")"
  sfdisk -J "$target" > "$tbl_after"
  python3 -I "$PLAN" same-table "$tbl_before" "$tbl_after" \
    || die "the table changed more than planned: restore it from $b.first-1MiB (docs/install.md)"
  echo "table: $(pname "$ESP_NR") EFI, $(pname "$DATA_NR") data"
  if ! $image; then
    # Tell Linux about the two new partitions (the disk is busy: no full re-read).
    partx -a --nr "$ESP_NR" "$target" 2>/dev/null || true
    partx -a --nr "$DATA_NR" "$target" 2>/dev/null || true
    udevadm settle 2>/dev/null || true
  fi
fi
rm -f "$tbl_before" "$tbl_after"

# Where mkfs, mtools and e2fsprogs find each partition: its device, or the image at
# an offset.
if $image; then
  esp_mt="$target@@$((ESP_START * 512))"
  data_ext="$target?offset=$((DATA_START * 512))"
else
  esp_dev="$(part_node "$ESP_START")" || die "Linux has no device for the new EFI partition: reboot Debian and run this again to finish"
  data_dev="$(part_node "$DATA_START")" || die "Linux has no device for the new data partition: reboot Debian and run this again to finish"
  # Before anything is formatted: each node must be exactly the planned partition, and
  # not in use (mounted or swap).
  for nd in "$esp_dev:$ESP_SIZE" "$data_dev:$DATA_SIZE"; do
    dev="${nd%%:*}"; want="${nd##*:}"
    got="$(cat "/sys/class/block/$(basename "$dev")/size" 2>/dev/null)"
    [ "$got" = "$want" ] || die "$dev is $got sectors, not the planned $want: nothing formatted"
    mounted "$dev" && die "$dev is in use: nothing formatted"
  done
  esp_mt="$esp_dev"; data_ext="$data_dev"
fi

# The data partition.
if [ "$STATE" = installed ]; then
  uuid="$(debugfs -R stats "$data_ext" 2>/dev/null | sed -n 's/^Filesystem UUID: *//p')"
  [ -n "$uuid" ] || die "can't read the data partition's UUID"
  echo "data: kept (UUID $uuid)"
else
  uuid="$(new_uuid)"
  if $image; then
    mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -U "$uuid" -E "offset=$((DATA_START * 512)),nodiscard" \
      "$target" $((DATA_SIZE / 8))
  else
    mkfs.ext3 -q -F -b 4096 -L KELLOS-DATA -U "$uuid" "$data_dev"
  fi
  e2fsck -fn "$data_ext" >/dev/null 2>&1 || die "the new data partition fails e2fsck"
  echo "data: formatted ext3 KELLOS-DATA (UUID $uuid)"
fi

# The EFI partition: the boot image's files, its ramdisk naming the data partition.
files="$(mktemp -d)"
trap 'rm -rf "$files"' EXIT
esp_extract "$usb_img" "$files" || die "can't read the boot image's files"
ramdisk_set_data_uuid "$files/ramdisk" "$uuid" || die "can't write /etc/kellos-data into the ramdisk"
need=$(du -sk "$files" | cut -f1)
[ $(( need + 8192 )) -lt $(( ESP_SIZE / 2 )) ] || die "the boot files ($((need >> 10)) MiB) don't fit the $(mib "$ESP_SIZE") EFI partition"
# FAT32 needs at least 65525 clusters, or UEFI firmware reads it as FAT16 and finds
# nothing: small EFI partitions get 512-byte clusters.
fat_opts=(-F 32 -n KELLOS)
[ "$ESP_SIZE" -lt $((512 << 11)) ] && fat_opts+=(-s 1)
if $image; then
  mkfs.fat "${fat_opts[@]}" -h "$ESP_START" --offset "$ESP_START" "$target" $((ESP_SIZE / 2)) >/dev/null 2>&1 \
    || die "mkfs.fat failed on the EFI partition"
else
  mkfs.fat "${fat_opts[@]}" "$esp_dev" >/dev/null
fi
esp_fill "$esp_mt" "$files" || die "copying the boot files failed"
echo "EFI: $(cd "$files" && du -sh . | cut -f1) of boot files written (kernel, ramdisk, bootloader)"
sync
# Nothing that was to stay the same changed.
check_same "${protect[@]}"

# The native Rust toolchain onto the data partition (/opt/rust), new or replaced.
if $toolchain; then
  tc_dist="$KELLOS_TOOLCHAIN_DIST"
  if ls "$tc_dist"/rustc-*-x86_64-unknown-kellos.tar.xz >/dev/null 2>&1; then
    if $image; then
      bash "$ROOT/tools/install-kellos-toolchain.sh" --data "$target" --offset $((DATA_START * 512)) "$tc_dist" | sed 's/^/rust: /'
    else
      bash "$ROOT/tools/install-kellos-toolchain.sh" --data "$data_dev" "$tc_dist" | sed 's/^/rust: /'
    fi
  else
    echo "rust: no Kellos toolchain build in $tc_dist (KELLOS_TOOLCHAIN_DIST): /opt/rust not installed" >&2
  fi
fi

# Firefox onto the data partition (/opt/firefox), new or replaced.
if $firefox; then
  if [ -x /usr/lib/firefox-esr/firefox-esr ]; then
    if $image && $update && debugfs -R "stat /opt/firefox" "$target?offset=$((DATA_START * 512))" 2>/dev/null | grep -q '^Inode:'; then
      echo "firefox: /opt/firefox kept (replacing it needs a real disk, which can be mounted)"
    elif $image; then
      bash "$ROOT/tools/install-firefox.sh" --data "$target" --offset $((DATA_START * 512)) | sed 's/^install-firefox: //; s/^/firefox: /'
    else
      bash "$ROOT/tools/install-firefox.sh" --data "$data_dev" | sed 's/^install-firefox: //; s/^/firefox: /'
    fi
  else
    echo "firefox: no Firefox ESR on this host (apt install firefox-esr): /opt/firefox not installed" >&2
  fi
fi

# The packages mkusb.sh fetched onto the data partition, new or upgraded.
if $packages; then
  pk_dir="$(dirname "$usb_img")/packages"
  if [ -d "$pk_dir" ]; then
    if $image; then
      bash "$ROOT/tools/install-packages.sh" --data "$target" --offset $((DATA_START * 512)) "$pk_dir" | sed 's/^/packages: /'
    else
      bash "$ROOT/tools/install-packages.sh" --data "$data_dev" "$pk_dir" | sed 's/^/packages: /'
    fi
  else
    echo "packages: no $pk_dir (tools/mkusb.sh fetches them): Steam's packages not installed" >&2
  fi
fi

# Again after those. They write to the data partition (an update's was protected until
# here), so not its regions.
others=()
for r in "${protect[@]}"; do
  off=${r%%:*}
  [ "$off" -ge $((DATA_START * 512)) ] && [ "$off" -lt $(((DATA_START + DATA_SIZE) * 512)) ] || others+=("$r")
done
check_same "${others[@]}"
echo "checked: boot code, existing partitions' entries and their first and last MiB unchanged"

echo
if $image; then echo "Done: $target"; exit 0; fi
sfdisk -l "$target" | sed -n '/^Device/,$p'
cat <<EOF

Done. To boot Kellos: restart and open the firmware's boot menu (often F8, F11 or F12;
Del/F2 for setup) and pick the UEFI entry for this disk ("UEFI: $(lsblk -dno MODEL "$target" | xargs)"
or similar). With no key pressed the machine keeps booting Debian as before.
EOF
if [ -d /sys/firmware/efi ]; then
  echo "This Linux booted in UEFI mode, so a boot entry can also be added:"
  echo "  efibootmgr -c -d $target -p $ESP_NR -L Kellos -l '\\efi\\boot\\bootx64.efi'"
else
  cat <<EOF
This Linux booted in legacy BIOS mode (GRUB in the MBR), so the firmware must offer
both: CSM/legacy for Debian and UEFI for Kellos ("UEFI and Legacy", or CSM enabled
with UEFI boot allowed). Secure Boot must be off: Kellos's bootloader isn't signed.
EOF
fi
echo "New kernel later: tools/mkusb.sh, then sudo $0 $target --update"
