# Shared by tools/install-disk.sh and tools/flashusb.sh (sourced, needs $ROOT): the
# files of the boot image's EFI system partition, and the data partition hint in its
# ramdisk (/etc/kellos-data, read by the kernel as /disk/etc/kellos-data: ext2::DATA_HINT).

# mtools (mcopy, mdir): installed, or fetched into target/mtools by get-mtools.sh.
kellos_mtools() {
  local d
  d="$("$ROOT/tools/get-mtools.sh")" || { echo "no mtools (apt install mtools)" >&2; return 1; }
  PATH="$d:$PATH"
  export MTOOLS_SKIP_CHECK=1
}

# The files every boot image's EFI partition holds (bootloader 0.11's layout).
ESP_FILES="boot.json efi/boot/bootx64.efi kernel-x86_64 ramdisk"

# esp_offset IMG: byte offset of partition 1 (the EFI partition) of a boot image.
esp_offset() {
  sfdisk -J "$1" | python3 -I -c 'import json,sys; print(json.load(sys.stdin)["partitiontable"]["partitions"][0]["start"] * 512)'
}

# esp_extract USB_IMG DIR: the files of the boot image's EFI partition into DIR.
esp_extract() {
  local img="$1" dir="$2" f
  rm -rf "$dir"; mkdir -p "$dir"
  mcopy -s -n -Q -i "$img@@$(esp_offset "$img")" '::*' "$dir/" || return 1
  for f in $ESP_FILES; do
    [ -s "$dir/$f" ] || { echo "no $f in the EFI partition of $img" >&2; return 1; }
  done
}

# ramdisk_set_data_uuid RAMDISK UUID: /etc/kellos-data in the ramdisk names the data
# filesystem this boot image uses, so with several data partitions attached (an
# internal install and a USB stick) each boot image picks its own.
ramdisk_set_data_uuid() {
  local rd="$1" uuid="$2" t
  t="$(mktemp)"
  printf '# The data partition this boot image mounts at /data (its filesystem UUID).\nUUID=%s\n' "$uuid" > "$t"
  # debugfs's mkdir of an existing directory fails (and has corrupted ext2 here before):
  # only make /etc when it isn't there.
  if ! debugfs -R "stat /etc" "$rd" 2>/dev/null | grep -q "Type: directory"; then
    debugfs -w -R "mkdir /etc" "$rd" >/dev/null 2>&1
  fi
  debugfs -w -R "rm /etc/kellos-data" "$rd" >/dev/null 2>&1 || true
  debugfs -w -R "write $t /etc/kellos-data" "$rd" >/dev/null 2>&1
  rm -f "$t"
  debugfs -R "cat /etc/kellos-data" "$rd" 2>/dev/null | grep -qx "UUID=$uuid" \
    || { echo "could not write /etc/kellos-data into $rd" >&2; return 1; }
  e2fsck -fn "$rd" >/dev/null 2>&1 || { echo "$rd fails e2fsck after writing /etc/kellos-data" >&2; return 1; }
}

# esp_fill MTOOLS_TARGET DIR: copy the boot files in DIR onto the empty FAT at
# MTOOLS_TARGET (a device, or IMG@@OFFSET) and read each one back.
esp_fill() {
  local t="$1" dir="$2" f chk
  ( cd "$dir" && mcopy -s -Q -i "$t" boot.json efi kernel-x86_64 ramdisk ::/ ) || return 1
  chk="$(mktemp)"
  for f in $ESP_FILES; do
    rm -f "$chk"
    mcopy -n -Q -i "$t" "::/$f" "$chk" && cmp -s "$dir/$f" "$chk" \
      || { rm -f "$chk"; echo "$f did not copy onto the EFI partition" >&2; return 1; }
  done
  rm -f "$chk"
}

# esp_set_image_uuid USB_IMG UUID: set the data partition hint in the ramdisk inside a
# boot image (its EFI partition), in place.
esp_set_image_uuid() {
  local img="$1" uuid="$2" off rd
  off="$(esp_offset "$img")"
  rd="$(mktemp)"
  mcopy -n -Q -i "$img@@$off" ::/ramdisk "$rd" || { rm -f "$rd"; return 1; }
  ramdisk_set_data_uuid "$rd" "$uuid" || { rm -f "$rd"; return 1; }
  mcopy -o -Q -i "$img@@$off" "$rd" ::/ramdisk || { rm -f "$rd"; return 1; }
  rm -f "$rd"
}

new_uuid() { cat /proc/sys/kernel/random/uuid; }
