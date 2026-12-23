#!/usr/bin/env bash
# Test tools/install-disk.sh on disk images (no root, no real disk touched):
#
#   tools/test-install-disk.sh [--no-boot]
#
# 1. MBR, like the development machine's NVMe after shrinking Debian: p1 ext4 "Debian"
#    (active) with GRUB-like boot code in sector 0, free space, then an extended
#    partition with a swap logical partition. Refusals first (dry run, too little
#    space, no free MBR slot), each leaving the image byte-identical; then the install,
#    after which the boot code, Debian, the extended chain and swap must be unchanged.
#    Then it is booted in QEMU (OVMF, the image as the only disk, on NVMe) twice: Kellos
#    must mount the new data partition at /data and keep files across the boots. Then
#    --update (a new boot image) must keep the data, and a third boot must see it.
# 2. GPT: a Linux partition and free space; install, two boots, the same checks.
#
# Builds its own boot image, target/install-test-usb/kellos-usb.img (mkusb.sh --no-gui
# --no-packages: Steam's are too big for the data partitions here; tools/test-steam.sh). The boots
# put a test script into the installed ramdisk's /etc/profile.d (read by the login
# shell) that counts boots in /root, writes a file into /etc once, and powers off.
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"
. tools/lib/kellos-esp.sh
kellos_mtools
boot=true
[ "${1:-}" = --no-boot ] && boot=false
W="$ROOT/target/install-test"
rm -rf "$W"; mkdir -p "$W"
# Its own boot image: no GUI (its autostart would hold the test's login shell) and
# small enough for the 128 MiB EFI partitions here.
USB="$ROOT/target/install-test-usb/kellos-usb.img"
KELLOS_USB_OUT="$(dirname "$USB")" tools/mkusb.sh --no-gui --no-packages >/dev/null
INSTALL=install_disk   # with this test's boot image (a later --usb-image wins)
install_disk() { local t="$1"; shift; "$ROOT/tools/install-disk.sh" "$t" --usb-image "$USB" "$@"; }
export KELLOS_TOOLCHAIN_DIST=/nonexistent   # the toolchain step: tools/test-desktop.sh
PLAN="$ROOT/tools/lib/disk-plan.py"
pass=0
ok() { echo "ok: $*"; pass=$((pass + 1)); }
fail() { echo "FAIL: $*" >&2; exit 1; }
whole() { sha256sum < "$1" | cut -d' ' -f1; }
# sha256 of COUNT sectors at START.
region() { dd if="$1" bs=512 skip="$2" count="$3" status=none | sha256sum | cut -d' ' -f1; }
# The installer must refuse (non-zero, message matching RE) and leave IMG unchanged.
refuses() { # what re img args...
  local what="$1" re="$2" img="$3"; shift 3
  local before out
  before="$(whole "$img")"
  if out="$("$INSTALL" "$img" --backup-dir "$W" "$@" 2>&1)"; then fail "$what: installer did not refuse"; fi
  echo "$out" | grep -qE "$re" || fail "$what: unexpected message: $out"
  [ "$(whole "$img")" = "$before" ] || fail "$what: the image changed"
  ok "$what: refused (\"$(echo "$out" | tail -1 | cut -c1-90)...\"), image unchanged"
}
# A dry run must succeed, print the plan and leave IMG unchanged.
dry_run() { # what img args...
  local what="$1" img="$2"; shift 2
  local before out
  before="$(whole "$img")"
  out="$("$INSTALL" "$img" --dry-run --backup-dir "$W" "$@" 2>&1)" || { echo "$out" >&2; fail "$what: dry run failed"; }
  echo "$out" | grep -q "nothing written" || fail "$what: no plan printed: $out"
  [ "$(whole "$img")" = "$before" ] || fail "$what: the image changed"
  ok "$what: plan printed, image unchanged"
}
fs_into() { # img start count mkfs-args...: an ext/fat/swap image written into IMG at START
  local img="$1" start="$2" count="$3"; shift 3
  local t="$W/part.img"
  rm -f "$t"; truncate -s $(( count * 512 )) "$t"
  "$@" "$t" >/dev/null
  dd if="$t" of="$img" bs=512 seek="$start" conv=notrunc status=none
  rm -f "$t"
}
debian_fs() { # img start count
  local r="$W/debian-root"
  rm -rf "$r"; mkdir -p "$r/etc" "$r/home/joel" "$r/boot/grub"
  echo "13.2" > "$r/etc/debian_version"; echo "Debian's own file" > "$r/home/joel/keep.txt"
  head -c 1048576 /dev/urandom > "$r/boot/grub/core.img"
  fs_into "$1" "$2" "$3" mke2fs -q -F -t ext4 -L Debian -d "$r"
  rm -rf "$r"
}

# The test script the boots run (in the ramdisk's /etc/profile.d, after the login shell
# reads /etc/profile.d on /data).
cat > "$W/zz-install-test.sh" <<'EOF'
n=$(cat /root/install-boots 2>/dev/null || echo 0); n=$((n + 1))
echo "$n" > /root/install-boots
echo "boot $n: $(grep ' /data ' /proc/mounts)" >> /root/install-log
[ -f /etc/install-note ] || echo "written on boot $n" > /etc/install-note
mkdir -p /usr/local/bin && printf '#!/bin/sh\necho installed-program-ran\n' > /usr/local/bin/hello-install && chmod +x /usr/local/bin/hello-install
hello-install >> /root/install-log 2>&1
sync
poweroff -f
EOF

# Put the test script into the ramdisk on the installed EFI partition at START.
add_test_script() { # img esp_start
  local mt="$1@@$(( $2 * 512 ))" rd="$W/rd.img" d
  rm -f "$rd"
  mcopy -n -Q -i "$mt" ::/ramdisk "$rd"
  d=""
  for part in etc profile.d; do
    d="$d/$part"
    debugfs -R "stat $d" "$rd" 2>/dev/null | grep -q "Type: directory" || debugfs -w -R "mkdir $d" "$rd" >/dev/null 2>&1
  done
  debugfs -w -R "rm /etc/profile.d/zz-install-test.sh" "$rd" >/dev/null 2>&1 || true
  debugfs -w -R "write $W/zz-install-test.sh /etc/profile.d/zz-install-test.sh" "$rd" >/dev/null 2>&1
  debugfs -w -R "sif /etc/profile.d/zz-install-test.sh mode 0100755" "$rd" >/dev/null 2>&1
  e2fsck -fn "$rd" >/dev/null 2>&1 || fail "ramdisk broken after adding the test script"
  mcopy -o -Q -i "$mt" "$rd" ::/ramdisk
  rm -f "$rd"
}

# Boot IMG (UEFI, NVMe, nothing else) until Kellos powers off. N: the boot's number.
boot_it() { # img n tag
  local img="$1" n="$2" tag="$3" log="$W/$3-boot$2.log" vars="$W/$3-vars.fd" kvm=()
  [ -f "$vars" ] || cp /usr/share/OVMF/OVMF_VARS_4M.fd "$vars"
  [ -w /dev/kvm ] && kvm=(-accel kvm -cpu host)
  set +e
  timeout --foreground 300 qemu-system-x86_64 -m 1G -smp 2 -machine q35 -no-reboot -display none \
    "${kvm[@]}" -nic none -monitor none \
    -drive "if=pflash,format=raw,unit=0,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd" \
    -drive "if=pflash,format=raw,unit=1,file=$vars" \
    -drive "if=none,id=nv,format=raw,file=$img" -device nvme,drive=nv,serial=kellos-install \
    -serial "file:$log" >/dev/null 2>&1
  local rc=$?
  set -e
  [ $rc = 0 ] || { tail -30 "$log" >&2; fail "$tag boot $n: QEMU exit $rc (124: Kellos did not power off in 300 s)"; }
  grep -q "\[serial\] kernel up" "$log" || { tail -30 "$log" >&2; fail "$tag boot $n: the kernel did not come up"; }
}

# Check the data partition at START after boot N: clean, mounted at /data, files kept.
check_data() { # img start n tag
  local img="$1" start="$2" n="$3" tag="$4" ext="$1?offset=$(( $2 * 512 ))" got
  e2fsck -fn "$ext" >/dev/null 2>&1 || { e2fsck -fn "$ext" >&2 || true; fail "$tag boot $n: data partition not clean"; }
  got="$(debugfs -R "cat /root/install-boots" "$ext" 2>/dev/null)"
  [ "$got" = "$n" ] || fail "$tag boot $n: /root/install-boots is '$got', not $n (files not kept?)"
  debugfs -R "cat /etc/install-note" "$ext" 2>/dev/null | grep -qx "written on boot 1" || fail "$tag boot $n: /etc/install-note from boot 1 missing"
  debugfs -R "cat /root/install-log" "$ext" 2>/dev/null | grep -q "installed-program-ran" || fail "$tag boot $n: the program in /usr/local/bin did not run"
  debugfs -R "stat /.kellos-layout" "$ext" 2>/dev/null | grep -q '^Inode:' || fail "$tag boot $n: no /.kellos-layout (persistence layout not made)"
  ok "$tag boot $n: /data mounted from the new partition, $(debugfs -R "cat /root/install-boots" "$ext" 2>/dev/null) boot(s) counted, e2fsck clean"
}

# Partition START/SIZE by number, from the table.
part() { # img nr field
  sfdisk -J "$1" | python3 -I -c 'import json,sys,re
for p in json.load(sys.stdin)["partitiontable"]["partitions"]:
    if re.search(r"(\d+)$", p["node"]).group(1) == sys.argv[1]: print(p[sys.argv[2]])' "$2" "$3"
}

############ 1. MBR (like the NVMe: Debian, free space, extended + swap at the end)
img="$W/mbr.img"
truncate -s 1G "$img"
sfdisk -q "$img" <<'EOF'
label: dos
label-id: 0x2b0c5a7e
start=2048, size=409600, type=83, bootable
start=1843200, size=253952, type=5
start=1845248, size=251904, type=82
EOF
head -c 440 /dev/zero | tr '\0' '\353' | dd of="$img" bs=1 conv=notrunc status=none   # "GRUB"
debian_fs "$img" 2048 409600
t="$W/swap.img"; rm -f "$t"; truncate -s $((251904 * 512)) "$t"; chmod 600 "$t"; mkswap -L swap "$t" >/dev/null 2>&1
dd if="$t" of="$img" bs=512 seek=1845248 conv=notrunc status=none; rm -f "$t"
# Protected: everything before the gap and the extended partition onwards, minus the
# two empty MBR entries (bytes 478..509) the install fills.
pre_boot="$(head -c 446 "$img" | sha256sum)"; pre_ent="$(dd if="$img" bs=1 skip=446 count=32 status=none | sha256sum)"
pre_sig="$(dd if="$img" bs=1 skip=510 count=2 status=none | sha256sum)"
pre_debian="$(region "$img" 1 411647)"; pre_ext="$(region "$img" 1843200 253952)"

dry_run "dry run" "$img" --esp-size 128M
refuses "data partition too big" "too small" "$img" --esp-size 128M --data-size 900M
refuses "update without an install" "no Kellos install to update" "$img" --update --esp-size 128M
# No free primary slot: the same disk with two more primaries in the way.
full="$W/full.img"; cp --sparse=always "$img" "$full"
printf 'start=411648, size=2048, type=83\nstart=413696, size=2048, type=83\n' | sfdisk -q --append "$full" >/dev/null 2>&1
refuses "no free MBR slot" "free primary slot" "$full" --esp-size 128M
rm -f "$full"
# Too little free space.
small="$W/small.img"; truncate -s 300M "$small"
printf 'label: dos\nstart=2048, size=409600, type=83\n' | sfdisk -q "$small"
refuses "too little free space" "too small" "$small" --esp-size 128M
rm -f "$small"

out="$("$INSTALL" "$img" --yes --esp-size 128M --backup-dir "$W" 2>&1)" || { echo "$out" >&2; fail "MBR install failed"; }
echo "$out" | sed 's/^/  | /'
[ "$(head -c 446 "$img" | sha256sum)" = "$pre_boot" ] || fail "MBR boot code changed"
[ "$(dd if="$img" bs=1 skip=446 count=32 status=none | sha256sum)" = "$pre_ent" ] || fail "existing MBR entries changed"
[ "$(dd if="$img" bs=1 skip=510 count=2 status=none | sha256sum)" = "$pre_sig" ] || fail "MBR signature changed"
[ "$(region "$img" 1 411647)" = "$pre_debian" ] || fail "Debian's partition (or the space before it) changed"
[ "$(region "$img" 1843200 253952)" = "$pre_ext" ] || fail "the extended partition or swap changed"
ok "MBR install: boot code, Debian, extended chain and swap byte-identical"
sfdisk -l "$img" | sed -n '/^Device/,$p' | sed 's/^/  | /'
[ "$(part "$img" 3 type)" = ef ] && [ "$(part "$img" 4 type)" = 7f ] || fail "p3/p4 not types ef/7f"
esp=$(part "$img" 3 start); data=$(part "$img" 4 start)
[ "$esp" = 411648 ] || fail "EFI partition not at the start of the free space (got $esp)"
uuid="$(debugfs -R stats "$img?offset=$((data * 512))" 2>/dev/null | sed -n 's/^Filesystem UUID: *//p')"
blkid -p -O $((data * 512)) "$img" | grep -q 'LABEL="KELLOS-DATA".*TYPE="ext3"' || fail "data partition is not ext3 KELLOS-DATA"
rd="$W/rd-check.img"; rm -f "$rd"; mcopy -n -Q -i "$img@@$((esp * 512))" ::/ramdisk "$rd"
debugfs -R "cat /etc/kellos-data" "$rd" 2>/dev/null | grep -qx "UUID=$uuid" || fail "the ramdisk's /etc/kellos-data doesn't name the data partition ($uuid)"
rm -f "$rd"
ok "p3 FAT32 EFI with the boot files, p4 ext3 KELLOS-DATA, ramdisk names UUID $uuid"
refuses "second install" "already has Kellos" "$img" --esp-size 128M
dry_run "update dry run" "$img" --update

if $boot; then
  add_test_script "$img" "$esp"
  boot_it "$img" 1 mbr; check_data "$img" "$data" 1 mbr
  boot_it "$img" 2 mbr; check_data "$img" "$data" 2 mbr
  [ "$(region "$img" 1 411647)" = "$pre_debian" ] && [ "$(region "$img" 1843200 253952)" = "$pre_ext" ] \
    || fail "Kellos wrote outside its data partition"
  ok "after two boots: Debian, extended and swap still byte-identical"
fi

# --update: a new boot image (here: the same one with a marker in its ramdisk).
cp "$USB" "$W/new-usb.img"
nrd="$W/new-rd.img"; mcopy -n -Q -i "$W/new-usb.img@@$(esp_offset "$W/new-usb.img")" ::/ramdisk "$nrd"
echo "new image" > "$W/marker"; debugfs -w -R "write $W/marker /new-image-marker" "$nrd" >/dev/null 2>&1
mcopy -o -Q -i "$W/new-usb.img@@$(esp_offset "$W/new-usb.img")" "$nrd" ::/ramdisk; rm -f "$nrd" "$W/marker"
pre_data="$(region "$img" "$data" "$(part "$img" 4 size)")"
out="$("$INSTALL" "$img" --update --yes --usb-image "$W/new-usb.img" --backup-dir "$W" 2>&1)" || { echo "$out" >&2; fail "--update failed"; }
[ "$(region "$img" "$data" "$(part "$img" 4 size)")" = "$pre_data" ] || fail "--update changed the data partition"
[ "$(region "$img" 1 411647)" = "$pre_debian" ] || fail "--update changed Debian"
rd="$W/rd-check.img"; rm -f "$rd"; mcopy -n -Q -i "$img@@$((esp * 512))" ::/ramdisk "$rd"
debugfs -R "stat /new-image-marker" "$rd" 2>/dev/null | grep -q '^Inode:' || fail "--update did not install the new ramdisk"
debugfs -R "cat /etc/kellos-data" "$rd" 2>/dev/null | grep -qx "UUID=$uuid" || fail "--update lost /etc/kellos-data"
rm -f "$rd"
ok "--update: new boot image on p3, data partition byte-identical, still names $uuid"
if $boot; then
  add_test_script "$img" "$esp"
  boot_it "$img" 3 mbr; check_data "$img" "$data" 3 mbr
fi

############ 2. GPT (an internal disk: a Linux partition and free space)
img="$W/gpt.img"
truncate -s 1G "$img"
sfdisk -q "$img" <<'EOF'
label: gpt
first-lba: 2048
start=2048, size=409600, type=0FC63DAF-8483-4772-8E79-3D69D8477DE4, name="Linux"
EOF
debian_fs "$img" 2048 409600
pre_boot="$(head -c 446 "$img" | sha256sum)"; pre_linux="$(region "$img" 2048 409600)"
dry_run "GPT dry run" "$img" --esp-size 128M
out="$("$INSTALL" "$img" --yes --esp-size 128M --data-size 512M --backup-dir "$W" 2>&1)" || { echo "$out" >&2; fail "GPT install failed"; }
echo "$out" | sed 's/^/  | /'
sfdisk -l "$img" | sed -n '/^Device/,$p' | sed 's/^/  | /'
[ "$(head -c 446 "$img" | sha256sum)" = "$pre_boot" ] || fail "GPT: protective MBR boot code changed"
[ "$(region "$img" 2048 409600)" = "$pre_linux" ] || fail "GPT: the Linux partition changed"
[ "$(part "$img" 1 name)" = Linux ] && [ "$(part "$img" 2 name)" = KELLOS-ESP ] && [ "$(part "$img" 3 name)" = KELLOS-DATA ] \
  || fail "GPT: partitions not Linux, KELLOS-ESP, KELLOS-DATA"
[ "$(part "$img" 3 size)" = $((512 << 11)) ] || fail "GPT: data partition not 512 MiB"
sfdisk -V "$img" >/dev/null 2>&1 || fail "GPT: sfdisk -V finds problems"
ok "GPT install: Linux partition byte-identical, KELLOS-ESP + KELLOS-DATA (512 MiB) added, table valid"
esp=$(part "$img" 2 start); data=$(part "$img" 3 start)
if $boot; then
  add_test_script "$img" "$esp"
  boot_it "$img" 1 gpt; check_data "$img" "$data" 1 gpt
  boot_it "$img" 2 gpt; check_data "$img" "$data" 2 gpt
  [ "$(region "$img" 2048 409600)" = "$pre_linux" ] || fail "GPT: Kellos wrote to the Linux partition"
  ok "GPT after two boots: Linux partition byte-identical"
fi

echo "test-install-disk: all $pass checks passed"
