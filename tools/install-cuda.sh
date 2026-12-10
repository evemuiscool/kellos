#!/usr/bin/env bash
# Install NVIDIA's CUDA driver library (libcuda) and user/cuda/cudatest onto an ext2
# image (default disk.img). libcuda is closed and must match the kernel driver's version
# exactly (target/nvidia/VERSION), so it comes from NVIDIA's .deb for that version:
#   libcuda1_<ver>-1_amd64.deb   libcuda.so.<ver>
# found in $NVIDIA_DEB_DIR (default: the local CUDA repo /var/cuda-repo-*-local).
# cudatest is compiled here with nvcc ($NVCC, default /usr/local/cuda/bin/nvcc, else
# nvcc on PATH): SASS for sm_75 only (no PTX, so libcuda never needs its JIT library),
# cudart linked statically. glibc must already be on the image, with nvidia-smi's
# libraries (tools/install-glibc.sh, tools/install-nvidia-smi.sh). In rust-os:
#   /disk/bin/cudatest
#   /lib/x86_64-linux-gnu/libcuda.so.1 -> /disk/lib/x86_64-linux-gnu/
#
#   tools/install-cuda.sh [image]
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
ver=$(cat "$root/target/nvidia/VERSION" 2>/dev/null) || { echo "install-cuda: run tools/build-nvidia.sh first" >&2; exit 1; }
debdir=${NVIDIA_DEB_DIR:-$(ls -d /var/cuda-repo-*-local 2>/dev/null | head -1)}
deb=$debdir/libcuda1_${ver}-1_amd64.deb
[ -f "$deb" ] || { echo "install-cuda: missing $deb (set NVIDIA_DEB_DIR)" >&2; exit 1; }
[ -f "$img" ] || { echo "install-cuda: no image $img" >&2; exit 1; }
nvcc=${NVCC:-$( [ -x /usr/local/cuda/bin/nvcc ] && echo /usr/local/cuda/bin/nvcc || command -v nvcc || true)}
[ -n "$nvcc" ] || { echo "install-cuda: no nvcc (set NVCC)" >&2; exit 1; }

pkg=$root/third_party/nvidia-smi/$ver   # next to nvidia-smi's files, same version
cuda=$pkg/usr/lib/x86_64-linux-gnu/libcuda.so.$ver
if [ ! -f "$cuda" ]; then
    mkdir -p "$pkg"
    dpkg-deb -x "$deb" "$pkg"
fi

out=$root/target/cuda
mkdir -p "$out"
src=$root/user/cuda/cudatest.cu
if [ ! -x "$out/cudatest" ] || [ "$src" -nt "$out/cudatest" ]; then
    "$nvcc" -O2 -gencode arch=compute_75,code=sm_75 -o "$out/cudatest" "$src"
fi

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
exists lib64/ld-linux-x86-64.so.2 || { echo "install-cuda: no glibc on $img (tools/install-glibc.sh)" >&2; exit 1; }

# Every glibc library either needs must already be there (install-nvidia-smi.sh puts
# libpthread, libdl, librt, libm next to libc).
libdir=/lib/x86_64-linux-gnu
for f in "$cuda" "$out/cudatest"; do
    for n in $(readelf -d "$f" | awk -F'[][]' '/NEEDED/ { print $2 }'); do
        [ "$n" = ld-linux-x86-64.so.2 ] && continue
        exists "lib/x86_64-linux-gnu/$n" || { echo "install-cuda: $n missing on $img (tools/install-nvidia-smi.sh)" >&2; exit 1; }
    done
done

size=$(( $(stat -c %s "$cuda") + $(stat -c %s "$out/cudatest") ))
bs=$(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 }')
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 }') * bs ))
if exists lib/x86_64-linux-gnu/libcuda.so.1; then
    free=$(( free + $(debugfs -R "stat lib/x86_64-linux-gnu/libcuda.so.1" "$img" 2>/dev/null | awk '/Size: / { for (i = 1; i <= NF; i++) if ($i == "Size:") print $(i + 1) }' | head -1) ))
fi
if [ "$free" -lt $((size + 8 * 1024 * 1024)) ]; then
    e2fsck -fy "$img" >/dev/null || true
    new=$(( $(stat -c %s "$img") + size + 32 * 1024 * 1024 ))
    truncate -s $new "$img"
    resize2fs -f "$img" >/dev/null 2>&1
    echo "grew $img to $((new >> 20)) MiB"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cmds=$tmp/cmds
: > "$cmds"
put() { # host-file disk-path mode
    exists "$2" && echo "rm $2" >> "$cmds"
    echo "write $1 $2" >> "$cmds"
    echo "sif $2 mode $3" >> "$cmds"
}
# libcuda is dlopen()ed as libcuda.so.1: install the real file under that name.
put "$cuda" lib/x86_64-linux-gnu/libcuda.so.1 0100644
put "$out/cudatest" bin/cudatest 0100755
debugfs -w -f "$cmds" "$img" >/dev/null 2>&1
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
# Check the big one made it.
debugfs -R "dump lib/x86_64-linux-gnu/libcuda.so.1 $tmp/check" "$img" >/dev/null 2>&1
cmp -s "$cuda" "$tmp/check" || { echo "install-cuda: libcuda did not copy into $img" >&2; exit 1; }
echo "installed libcuda $ver + cudatest into $img"
