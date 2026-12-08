#!/usr/bin/env bash
# Build, boot in QEMU without a window, and save a screenshot to screen.png
set -e
cd "$(dirname "$0")"
cargo bootimage
S=$(mktemp -d)
qemu-system-x86_64 -drive format=raw,file=target/x86_64-rust_os/debug/bootimage-rust-os.bin \
  -display none -monitor unix:$S/mon.sock,server,nowait -daemonize -pidfile $S/q.pid
sleep 3
echo "screendump $S/screen.ppm" | socat - unix-connect:$S/mon.sock >/dev/null
sleep 1; kill "$(cat $S/q.pid)"
convert $S/screen.ppm screen.png && echo "Saved screen.png"
rm -rf "$S"
