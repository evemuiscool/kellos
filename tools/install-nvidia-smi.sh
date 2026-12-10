#!/usr/bin/env bash
# Install NVIDIA's nvidia-smi and NVML (libnvidia-ml) onto an ext2 image (default
# disk.img). They are closed glibc programs and must match the kernel driver's version
# exactly (target/nvidia/VERSION), so they come from NVIDIA's own .debs for that version:
#   nvidia-driver-cuda_<ver>-1_amd64.deb   /usr/bin/nvidia-smi
#   libnvidia-ml1_<ver>-1_amd64.deb        libnvidia-ml.so.<ver>
# found in $NVIDIA_DEB_DIR (default: the local CUDA repo /var/cuda-repo-*-local).
# glibc must already be on the image (tools/install-glibc.sh): this adds the glibc
# libraries nvidia-smi needs (libpthread, libdl, librt stubs) next to it. In rust-os:
#   /disk/bin/nvidia-smi
#   /lib/x86_64-linux-gnu/libnvidia-ml.so.1 -> /disk/lib/x86_64-linux-gnu/
#
#   tools/install-nvidia-smi.sh [image]
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
ver=$(cat "$root/target/nvidia/VERSION" 2>/dev/null) || { echo "install-nvidia-smi: run tools/build-nvidia.sh first" >&2; exit 1; }
debdir=${NVIDIA_DEB_DIR:-$(ls -d /var/cuda-repo-*-local 2>/dev/null | head -1)}
smi_deb=$debdir/nvidia-driver-cuda_${ver}-1_amd64.deb
ml_deb=$debdir/libnvidia-ml1_${ver}-1_amd64.deb
for d in "$smi_deb" "$ml_deb"; do
    [ -f "$d" ] || { echo "install-nvidia-smi: missing $d (set NVIDIA_DEB_DIR)" >&2; exit 1; }
done
[ -f "$img" ] || { echo "install-nvidia-smi: no image $img" >&2; exit 1; }

pkg=$root/third_party/nvidia-smi/$ver
if [ ! -x "$pkg/usr/bin/nvidia-smi" ]; then
    rm -rf "$pkg"; mkdir -p "$pkg"
    dpkg-deb -x "$smi_deb" "$pkg"
    dpkg-deb -x "$ml_deb" "$pkg"
fi
smi=$pkg/usr/bin/nvidia-smi
ml=$pkg/usr/lib/x86_64-linux-gnu/libnvidia-ml.so.$ver
libdir=/lib/x86_64-linux-gnu

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
exists lib64/ld-linux-x86-64.so.2 || { echo "install-nvidia-smi: no glibc on $img (tools/install-glibc.sh)" >&2; exit 1; }

# glibc libraries both need (NEEDED entries; on glibc >= 2.34 libpthread/libdl/librt
# are stubs, but the loader still wants the files).
declare -A libs=()
for f in "$smi" "$ml"; do
    for n in $(readelf -d "$f" | awk -F'[][]' '/NEEDED/ { print $2 }'); do libs["$libdir/$n"]=1; done
done

size=$(( $(stat -c %s "$smi") + $(stat -c %s "$ml") ))
for l in "${!libs[@]}"; do size=$((size + $(stat -L -c %s "$l"))); done
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 }') * $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 }') ))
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
for l in "${!libs[@]}"; do put "$(readlink -f "$l")" "lib/x86_64-linux-gnu/$(basename "$l")" 0100644; done
# NVML is dlopen()ed as libnvidia-ml.so.1: install the real file under that name.
put "$ml" lib/x86_64-linux-gnu/libnvidia-ml.so.1 0100644
put "$smi" bin/nvidia-smi 0100755
debugfs -w -f "$cmds" "$img" >/dev/null 2>&1
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed nvidia-smi + libnvidia-ml $ver (${#libs[@]} glibc libraries) into $img"
