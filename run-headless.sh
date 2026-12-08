#!/usr/bin/env bash
# Build, boot in QEMU without a window (same machine/firmware as `cargo run`, see
# tools/runner.sh: RUSTOS_BOOT=bios and RUSTOS_MACHINE=pc work here too), save a
# screenshot of the console to screen.png and the serial log to serial.log.
#   ./run-headless.sh [seconds to wait before the screenshot, default 8]
set -e
cd "$(dirname "$0")"
cargo build
S=$(mktemp -d)
RUSTOS_DISPLAY=none RUSTOS_SERIAL="file:$S/serial.log" \
RUSTOS_QEMU_EXTRA="-monitor unix:$S/mon.sock,server,nowait -daemonize -pidfile $S/q.pid" \
  tools/runner.sh target/x86_64-rust_os/debug/rust-os
sleep "${1:-8}"
echo "screendump $S/screen.ppm" | socat - unix-connect:$S/mon.sock >/dev/null
sleep 1; kill "$(cat $S/q.pid)"
convert $S/screen.ppm screen.png && echo "Saved screen.png"
cp "$S/serial.log" serial.log && echo "Saved serial.log"
rm -rf "$S"
