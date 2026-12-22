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
# NVIDIA's ioctl headers, for nvctl.
NV=../third_party/nvidia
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

# 32-bit programs (docs/abi32.md): Linux's i386 ABI, and the native Kellos one (the same
# note in an ELF32). Freestanding, so gcc needs no 32-bit libraries for them.
CFLAGS32=(-m32 -march=i686 -msse2 -static -nostdlib -ffreestanding -fno-builtin
          -fno-tree-loop-distribute-patterns -fno-stack-protector -fcf-protection=none
          -fno-asynchronous-unwind-tables -O2 -Wall -Wextra -Wno-unused-parameter
          -Wl,--build-id=none -Wl,-z,noexecstack)
if echo 'int x;' | gcc -m32 -x c -c - -o /dev/null 2>/dev/null; then
    gcc "${CFLAGS32[@]}" -fno-pie -no-pie c32/lin32test.c -o bin/lin32test
    gcc "${CFLAGS32[@]}" -fno-pie -no-pie -DKELLOS32 kellos/note.S c32/kel32test.c -o bin/kel32test
    gcc "${CFLAGS32[@]}" -fno-pie -no-pie -DKELLOS32 -DKELLOS_ABI_VERSION=99 kellos/note.S c32/kel32test.c -o bin/kel32test-v99
    # The sound, mouse, timer, signal, System V IPC and waitid tests again: their structures differ in 32-bit programs.
    for name in sndtest mousetest ptimertest busysig faulttest sysvtest waitidtest; do
        gcc "${CFLAGS32[@]}" -fno-pie -no-pie c/crt.c "c/$name.c" -o "bin/${name}32"
    done
else
    echo "user/build.sh: gcc has no -m32: leaving out the 32-bit test programs" >&2
fi

# Rust program: built for the bare-metal target, linked non-PIE at the user base.
( cd rust-hello &&
  RUSTFLAGS="-C relocation-model=static -C link-arg=--image-base=$BASE" \
  cargo build --release --offline --target x86_64-unknown-none -q &&
  cp target/x86_64-unknown-none/release/rust-hello ../bin/rust-hello )
