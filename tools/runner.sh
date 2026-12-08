#!/usr/bin/env bash
# Cargo runner (`cargo run` / `cargo test`): kernel ELF -> boot image -> QEMU.
#
#   tools/runner.sh <kernel-elf> [extra QEMU args...]
#
# Environment:
#   RUSTOS_BOOT=uefi|bios     firmware (default uefi: OVMF; bios: SeaBIOS fallback)
#   RUSTOS_MACHINE=q35|pc     QEMU machine (default q35; pc = i440fx with PIIX IDE)
#   RUSTOS_DISPLAY=...        QEMU -display for `cargo run` (default: QEMU's own choice)
#   RUSTOS_SERIAL=stdio       QEMU -serial target for `cargo run` (e.g. file:serial.log)
#   RUSTOS_QEMU_EXTRA="..."   extra QEMU arguments
#   RUSTOS_TEST_TIMEOUT=300   seconds before a test kernel is killed
#
# Test kernels (anything under target/*/deps/) get isa-debug-exit, no display, the
# test disk as a snapshot, and the per-test devices below; the runner turns QEMU's
# exit code into pass/fail.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
exe="$1"; shift
name="$(basename "$exe")"
BOOT="${RUSTOS_BOOT:-uefi}"
MACHINE="${RUSTOS_MACHINE:-q35}"
# Tests that need the i440fx machine (PIIX IDE) are named *_pc.
case "$name" in *_pc-*|*_pc) MACHINE=pc ;; esac
OUT="$ROOT/target/boot"
mkdir -p "$OUT"

# ---- the image builder (host tool, bootloader 0.11) ----
# Built from outside the kernel tree so the kernel's .cargo/config.toml (custom target,
# build-std) doesn't apply. Cargo only rebuilds it when its sources change.
IB="$ROOT/target/image-builder/release/image-builder"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/tools/image-builder/Cargo.toml" \
    --target-dir "$ROOT/target/image-builder" ) || { echo "runner: building tools/image-builder failed" >&2; exit 1; }

test_mode=false
# Test binaries live in target/<triple>/<profile>/deps/ (or build/*/out/ on newer cargo);
# the main kernel is target/<triple>/<profile>/rust-os.
[ "$(basename "$(dirname "$exe")")" != debug ] && [ "$(basename "$(dirname "$exe")")" != release ] && test_mode=true

img="$OUT/$name-$BOOT.img"
ib_args=("$exe" "--$BOOT" "$img")
$test_mode && ib_args+=(--quiet)
"$IB" "${ib_args[@]}"

# ---- QEMU command line ----
serial=stdio
$test_mode || serial="${RUSTOS_SERIAL:-stdio}"
q=(qemu-system-x86_64 -m 1G -serial "$serial" -no-reboot)
case "$MACHINE" in
  q35) q+=(-machine q35) ;;
  pc)  q+=(-machine pc) ;;
  *) echo "runner: unknown RUSTOS_MACHINE=$MACHINE" >&2; exit 1 ;;
esac
if [ "$BOOT" = uefi ]; then
  OVMF_CODE=/usr/share/OVMF/OVMF_CODE_4M.fd
  vars="$OUT/$name-OVMF_VARS_4M.fd"
  cp /usr/share/OVMF/OVMF_VARS_4M.fd "$vars" # fresh NVRAM every boot
  q+=(-drive "if=pflash,format=raw,unit=0,readonly=on,file=$OVMF_CODE"
      -drive "if=pflash,format=raw,unit=1,file=$vars")
fi
# Disks: the boot image is disk 0, the ext2 data disk is disk 1. `if=ide` puts them on
# the PIIX IDE primary channel (master/slave) on pc, on AHCI ports 0/1 on q35.
q+=(-drive "format=raw,file=$img,if=ide,index=0")

if $test_mode; then
  q+=(-device isa-debug-exit,iobase=0xf4,iosize=0x04 -display none
      -drive "file=$ROOT/target/test-disk.img,format=raw,if=ide,index=1,snapshot=on"
      -netdev user,id=net0 -device e1000,netdev=net0
      # edu (PCI 1234:11e8) raises MSIs on command; nvme (1b36:0010, no namespace) is
      # the MSI-X test device. See tests/msi.rs.
      -device edu -device nvme,serial=rustos-msix)
  case "$name" in
    pcie_q35*) q+=(-machine q35 -device pcie-root-port,id=rp0,chassis=1,bus=pcie.0) ;;
  esac
else
  # Host localhost:8080 -> guest :80 (try `httpd -f -p 80 -h /etc &`, then curl
  # localhost:8080/motd), localhost:2323 -> guest :23 (telnetd / nc -l -p 23).
  q+=(-drive "file=$ROOT/disk.img,format=raw,if=ide,index=1"
      -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:8080-:80,hostfwd=tcp:127.0.0.1:2323-:23"
      -device e1000,netdev=net0)
  [ -n "${RUSTOS_DISPLAY:-}" ] && q+=(-display "$RUSTOS_DISPLAY")
fi
# shellcheck disable=SC2206
[ -n "${RUSTOS_QEMU_EXTRA:-}" ] && q+=($RUSTOS_QEMU_EXTRA)
q+=("$@")

if ! $test_mode; then
  exec "${q[@]}"
fi

# isa-debug-exit: QEMU exits with (code << 1) | 1; the kernel writes 0x10 for success.
set +e
timeout --foreground "${RUSTOS_TEST_TIMEOUT:-300}" "${q[@]}"
rc=$?
set -e
case $rc in
  33) exit 0 ;;
  124) echo "runner: $name timed out after ${RUSTOS_TEST_TIMEOUT:-300}s" >&2; exit 1 ;;
  *) echo "runner: $name failed (QEMU exit code $rc)" >&2; exit 1 ;;
esac
