#!/usr/bin/env bash
# Build Kellos for coverage-guided fuzzing (docs/syzkaller.md): every basic block and
# comparison calls the hooks in csrc/lib/kcov.c, and /sys/kernel/debug/kcov exists.
#
#   tools/build-kcov.sh      -> target/kcov/kellos      the kernel ELF (with debug info)
#                               target/kcov/kellos.img  a BIOS boot image of it
#
# Everything is built in its own target directory, so an ordinary build isn't redone.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
out="$ROOT/target/kcov"
mkdir -p "$out"
cov="-Cpasses=sancov-module -Cllvm-args=-sanitizer-coverage-level=3"
cov+=" -Cllvm-args=-sanitizer-coverage-trace-pc -Cllvm-args=-sanitizer-coverage-trace-compares"
( cd "$ROOT" && RUSTFLAGS="--cfg kellos_kcov $cov" CARGO_TARGET_DIR="$out/build" cargo build "$@" )
cp "$out/build/x86_64-kellos/debug/kellos" "$out/kellos"
ib="$ROOT/target/image-builder"
( cd / && cargo +nightly build -q --release --manifest-path "$ROOT/tools/image-builder/Cargo.toml" --target-dir "$ib" )
mkdir -p "$out/obj"; ln -sf ../kellos "$out/obj/vmlinux" # where syzkaller looks for it
"$ib/release/image-builder" "$out/kellos" --bios "$out/kellos.img" --quiet
echo "built $out/kellos.img"
