#!/usr/bin/env bash
# Build all user programs into user/bin/ as static x86_64 ELF executables
# linked at 0x4040_0000 inside the user region.
set -euo pipefail
cd "$(dirname "$0")"
mkdir -p bin
rm -f bin/*
BASE=0x40400000

CFLAGS=(-static -nostdlib -fno-pie -no-pie -ffreestanding -fno-builtin
        -fno-tree-loop-distribute-patterns -fno-stack-protector -fcf-protection=none
        -fno-asynchronous-unwind-tables -O2 -Wall -Wextra -Wno-unused-parameter
        -Wl,-Ttext-segment=$BASE -Wl,--build-id=none -Wl,-z,noexecstack)
# NVIDIA's ioctl headers, for nvctl (present after tools/build-nvidia.sh).
NV=../third_party/nvidia-open
NVINC=(-I$NV/kernel-open/common/inc -I$NV/src/nvidia/arch/nvalloc/unix/include -I$NV/src/common/sdk/nvidia/inc)
# ... and NVKMS's, for nvkms.
NVKMSINC=(-I$NV/src/nvidia-modeset/interface -I$NV/kernel-open/nvidia-modeset -I$NV/src/common/unix/common/inc
          -I$NV/src/common/unix/common/utils/interface -I$NV/src/common/sdk/nvidia/inc -I$NV/src/common/inc)
for src in c/*.c; do
    name=$(basename "$src" .c)
    [ "$name" = crt ] && continue
    extra=()
    [ "$name" = nvctl ] && extra=("${NVINC[@]}")
    [ "$name" = nvkms ] && extra=("${NVKMSINC[@]}")
    [ "$name" = nvscan ] && extra=("${NVINC[@]}" "${NVKMSINC[@]}")
    [ "$name" = uvmtest ] && extra=("${NVINC[@]}" -I$NV/kernel-open/nvidia-uvm)
    [ "$name" = uvmgpu ] && extra=("${NVINC[@]}" -I$NV/kernel-open/nvidia-uvm)
    gcc "${CFLAGS[@]}" "${extra[@]}" c/crt.c "$src" -o "bin/$name"
done

# Kellos-native (ELF-branded, docs/abi.md) builds: the same source plus the ABI note.
gcc "${CFLAGS[@]}" c/crt.c kellos/note.S c/abitest.c -o bin/kabitest
# ... and one branded for an ABI version the kernel doesn't know (execve must refuse it).
gcc "${CFLAGS[@]}" -DKELLOS_ABI_VERSION=99 c/crt.c kellos/note.S c/abitest.c -o bin/kabitest-v99

# Rust program: built for the bare-metal target, linked non-PIE at the user base.
( cd rust-hello &&
  RUSTFLAGS="-C relocation-model=static -C link-arg=--image-base=$BASE" \
  cargo build --release --offline --target x86_64-unknown-none -q &&
  cp target/x86_64-unknown-none/release/rust-hello ../bin/rust-hello )
