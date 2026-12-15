#!/usr/bin/env bash
# The OS-independent core of NVIDIA's open GPU kernel driver, for kellos:
#   tools/build-nvidia.sh  ->  target/nvidia/nv-kernel.o     (link with KELLOS_NVIDIA=that path)
#                              target/nvidia/undefined.txt   (symbols our glue must provide)
#                              target/nvidia/nv-modeset-kernel.o + modeset-undefined.txt (display core)
#                              target/nvidia/gsp_tu10x.bin   (GSP firmware, Turing; and ucodes)
#                              target/nvidia/VERSION
#
#   (no option)      copy the prebuilt files in third_party/nvidia: no network, no compiling,
#                    works on Kellos too. Builds from source if NV_VERSION is another version.
#   --from-source    clone NVIDIA's repository into third_party/nvidia-open and build it
#   --update-prebuilt  --from-source, then refresh third_party/nvidia (to commit it)
#
# The version is pinned: nv-kernel.o, the GSP firmware and NVIDIA's user-space GL/Vulkan
# libraries must all be the same release. 610.43.02 is what the development host runs.
set -euo pipefail
NV_VERSION=${NV_VERSION:-610.43.02}
root=$(cd "$(dirname "$0")/.." && pwd)
tp=$root/third_party
src=$tp/nvidia-open
pre=$tp/nvidia
out=$root/target/nvidia
files="nv-kernel.o nv-modeset-kernel.o undefined.txt modeset-undefined.txt gsp_tu10x.bin ucodes_tu10x.bin VERSION"

from_source=false update=false
case "${1:-}" in
    "") ;;
    --from-source) from_source=true ;;
    --update-prebuilt) from_source=true update=true ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    *) echo "build-nvidia: unknown argument $1 (--help)" >&2; exit 1 ;;
esac

if ! $from_source && [ "$(cat "$pre/VERSION" 2>/dev/null)" = "$NV_VERSION" ]; then
    mkdir -p "$out"
    for f in $files; do cp "$pre/$f" "$out/$f"; done
    echo "NVIDIA $NV_VERSION: prebuilt, third_party/nvidia -> $out"
    exit 0
fi

if [ ! -d "$src/.git" ] || [ "$(git -C "$src" describe --tags 2>/dev/null)" != "$NV_VERSION" ]; then
    rm -rf "$src"
    git clone -q --depth 1 --branch "$NV_VERSION" \
        https://github.com/NVIDIA/open-gpu-kernel-modules.git "$src"
fi

# NVIDIA's makefiles put user@host in the objects' version strings: not the builder's.
export NV_BUILD_USER=kellos NV_BUILD_HOST=kellos

# NVIDIA's own makefile and flags (-mcmodel=kernel, no SSE, retpoline thunks extern).
make -C "$src/src/nvidia" -j"$(nproc)" >"$src/build.log" 2>&1 || { grep -E "error|\*\*\*" "$src/build.log" | head -30; exit 1; }
mkdir -p "$out"
cp "$src/src/nvidia/_out/Linux_x86_64/nv-kernel.o" "$out/nv-kernel.o"
nm -u "$out/nv-kernel.o" | awk '{print $2}' | sort >"$out/undefined.txt"

# Display core (nvidia-modeset.ko's binary part). On Linux it is a separate module, so it
# may define the same symbols as nv-kernel.o; we link both into one kernel, so weaken
# its copy of every such duplicate (today only nvstatusToString, identical code).
make -C "$src/src/nvidia-modeset" -j"$(nproc)" >"$src/build-modeset.log" 2>&1 || { grep -E "error|\*\*\*" "$src/build-modeset.log" | head -30; exit 1; }
ms=$src/src/nvidia-modeset/_out/Linux_x86_64/nv-modeset-kernel.o
dups=$(comm -12 <(nm --defined-only -g "$ms" | awk '{print $3}' | sort) \
                <(nm --defined-only -g "$out/nv-kernel.o" | awk '{print $3}' | sort))
objcopy $(for s in $dups; do printf -- '-W %s ' "$s"; done) "$ms" "$out/nv-modeset-kernel.o"
nm -u "$out/nv-modeset-kernel.o" | awk '{print $2}' | sort >"$out/modeset-undefined.txt"

# GSP firmware: from the host's driver install if it is the same version, else from
# NVIDIA's .run package (the firmware is not in the open-source repository).
fw=/lib/firmware/nvidia/$NV_VERSION
if [ ! -f "$fw/gsp_tu10x.bin" ]; then
    mkdir -p "$tp/dl" && cd "$tp/dl"
    run=NVIDIA-Linux-x86_64-$NV_VERSION.run
    [ -f "$run" ] || curl -fsSLO "https://download.nvidia.com/XFree86/Linux-x86_64/$NV_VERSION/$run"
    rm -rf "nv-$NV_VERSION" && sh "$run" --extract-only --target "nv-$NV_VERSION" >/dev/null
    fw=$tp/dl/nv-$NV_VERSION/firmware
fi
cp "$fw/gsp_tu10x.bin" "$fw/ucodes_tu10x.bin" "$out/"
echo "$NV_VERSION" >"$out/VERSION"
echo "nv-kernel.o $NV_VERSION: $(wc -l <"$out/undefined.txt") undefined symbols, nv-modeset-kernel.o: $(wc -l <"$out/modeset-undefined.txt") -> $out"

$update || exit 0
# third_party/nvidia: the files above, and the NVIDIA sources (unmodified, same layout as
# the repository) that build.rs compiles against and user/c's NVIDIA tools include.
# README.md and LICENSE.firmware there are ours to keep.
mkdir -p "$pre"
for f in $files; do install -m 644 "$out/$f" "$pre/$f"; done
rm -rf "$pre/kernel-open" "$pre/src"
cp "$src/COPYING" "$pre/COPYING"
{
    git -C "$src" ls-files kernel-open/common/inc kernel-open/nvidia kernel-open/nvidia-modeset kernel-open/nvidia-uvm
    cd "$root/user"
    nv=../third_party/nvidia-open
    # user/build.sh's include paths (NVINC, NVKMSINC), per program.
    inc=(-I$nv/kernel-open/common/inc -I$nv/src/nvidia/arch/nvalloc/unix/include -I$nv/src/common/sdk/nvidia/inc)
    kms=(-I$nv/src/nvidia-modeset/interface -I$nv/kernel-open/nvidia-modeset -I$nv/src/common/unix/common/inc
         -I$nv/src/common/unix/common/utils/interface -I$nv/src/common/sdk/nvidia/inc -I$nv/src/common/inc)
    for t in nvctl nvkms nvscan uvmtest uvmgpu; do
        case $t in
            nvctl) f=("${inc[@]}") ;;
            nvkms) f=("${kms[@]}") ;;
            nvscan) f=("${inc[@]}" "${kms[@]}") ;;
            *) f=("${inc[@]}" -I$nv/kernel-open/nvidia-uvm) ;;
        esac
        gcc -M -ffreestanding "${f[@]}" "c/$t.c"
    done | tr ' \\' '\n\n' | sed -n "s|^$nv/||p"
} | sort -u | tar -C "$src" -cf - -T - | tar -C "$pre" -xf -
echo "third_party/nvidia: updated ($(du -sh "$pre" | cut -f1))"
