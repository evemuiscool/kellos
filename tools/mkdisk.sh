#!/usr/bin/env bash
# Create an ext2 disk image for rust-os:  tools/mkdisk.sh <image> [label]
# Inspect it from Linux without mounting:  debugfs -R 'ls -l /' disk.img
# Check it:                                e2fsck -fn disk.img
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
img=$1
label=${2:-rust-os}
mkdir -p "$(dirname "$img")"
rm -f "$img"
truncate -s 32M "$img"
# 1 KiB blocks, 128-byte inodes, no hashed directory index (we only do linear dirs).
mkfs.ext2 -q -F -b 1024 -I 128 -O ^dir_index -L "$label" "$img"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cat > "$tmp/README.txt" <<'TXT'
This file lives on an ext2 disk image (disk.img) created on the host with mkfs.ext2.
Anything you write under /disk survives reboots.
TXT
debugfs -w -f - "$img" >/dev/null <<CMDS
mkdir docs
write $tmp/README.txt README.txt
write $tmp/README.txt docs/copy.txt
CMDS
