#!/usr/bin/env bash
# Install NVIDIA's Vulkan driver and the Vulkan loader + tools onto an ext2 image
# (default disk.img). The driver is closed and must match the kernel driver's version
# exactly (target/nvidia/VERSION), so it comes from NVIDIA's .debs for that version in
# $NVIDIA_DEB_DIR (default: the local CUDA repo /var/cuda-repo-*-local):
#   libglx-nvidia0         libGLX_nvidia.so.<ver>   (the Vulkan ICD itself)
#   libnvidia-glcore       libnvidia-glcore.so.<ver>, libnvidia-tls.so.<ver>
#   libnvidia-eglcore      libnvidia-eglcore.so.<ver>, libnvidia-glsi.so.<ver>
#   libnvidia-gpucomp      libnvidia-gpucomp.so.<ver>  (shader compiler)
#   libnvidia-glvkspirv    libnvidia-glvkspirv.so.<ver>  (SPIR-V front end)
#   libegl-nvidia0         libEGL_nvidia.so.<ver>
#   nvidia-vulkan-icd      nvidia_icd.json
#   nvidia-egl-icd         10_nvidia.json (glvnd's EGL vendor file)
# The ICD starts up through EGL: it dlopen()s libEGL.so.1 (glvnd), which loads NVIDIA's
# EGL vendor library, which loads eglcore. The Vulkan loader (libvulkan.so.1), glvnd's
# libEGL + libGLdispatch, vulkaninfo and vkcube are the host's, with every library they
# and the driver need (libGLX_nvidia links libX11/libXext even when no X server is used). glibc must already be on the image (tools/install-glibc.sh,
# tools/install-nvidia-smi.sh). In rust-os:
#   /disk/bin/vulkaninfo, /disk/bin/vkcube
#   /disk/bin/vkdisplay   user/vulkan/vkdisplay.c, built here against the Vulkan-Headers
#                         matching the host loader (cloned into third_party/vulkan-headers):
#                         VK_KHR_display straight to the monitor. vkcube --wsi display
#                         1.4.304 can't: it makes the surface before choosing the GPU.
#   /disk/bin/vkscene     user/vulkan/vkscene.c + shaders/: a lit, rippling field of
#                         cubes (shaders, vertex/uniform buffers, depth) on the display.
#   /lib/x86_64-linux-gnu/*.so*  -> /disk/lib/x86_64-linux-gnu/
#   /usr/share/vulkan/icd.d/nvidia_icd.json -> /disk/usr/share/vulkan/icd.d/
#   /usr/share/glvnd/egl_vendor.d/10_nvidia.json -> /disk/usr/share/glvnd/egl_vendor.d/
#
#   tools/install-vulkan.sh [image]
set -euo pipefail
export PATH="$PATH:/sbin:/usr/sbin"
root=$(cd "$(dirname "$0")/.." && pwd)
img=${1:-$root/disk.img}
ver=$(cat "$root/target/nvidia/VERSION" 2>/dev/null) || { echo "install-vulkan: run tools/build-nvidia.sh first" >&2; exit 1; }
debdir=${NVIDIA_DEB_DIR:-$(ls -d /var/cuda-repo-*-local 2>/dev/null | head -1)}
debs=()
for p in libglx-nvidia0 libnvidia-glcore libnvidia-eglcore libnvidia-gpucomp libnvidia-glvkspirv libegl-nvidia0 nvidia-vulkan-icd nvidia-egl-icd; do
    d=$debdir/${p}_${ver}-1_amd64.deb
    [ -f "$d" ] || { echo "install-vulkan: missing $d (set NVIDIA_DEB_DIR)" >&2; exit 1; }
    debs+=("$d")
done
[ -f "$img" ] || { echo "install-vulkan: no image $img" >&2; exit 1; }
hostlib=/lib/x86_64-linux-gnu
for f in "$hostlib/libvulkan.so.1" "$hostlib/libEGL.so.1" "$hostlib/libGLdispatch.so.0" /usr/bin/vulkaninfo /usr/bin/vkcube; do
    [ -e "$f" ] || { echo "install-vulkan: no $f on the host (apt install libvulkan1 libegl1 vulkan-tools)" >&2; exit 1; }
done

# vkdisplay, against headers of the host loader's version.
lver=$(readlink -f "$hostlib/libvulkan.so.1" | sed 's/.*\.so\.1\./v1./')
hdr=$root/third_party/vulkan-headers
if [ ! -f "$hdr/include/vulkan/vulkan_core.h" ] || [ "$(git -C "$hdr" describe --tags 2>/dev/null)" != "$lver" ]; then
    rm -rf "$hdr"
    git clone -q --depth 1 -b "$lver" https://github.com/KhronosGroup/Vulkan-Headers "$hdr" 2>/dev/null ||
        { echo "install-vulkan: could not fetch Vulkan-Headers $lver" >&2; exit 1; }
fi
vkdisplay=$root/target/vulkan/vkdisplay
vksrc=$root/user/vulkan/vkdisplay.c
if [ ! -x "$vkdisplay" ] || [ "$vksrc" -nt "$vkdisplay" ]; then
    mkdir -p "$(dirname "$vkdisplay")"
    gcc -O2 -Wall -Wextra -Wno-unused-parameter -I"$hdr/include" "$vksrc" "$hostlib/libvulkan.so.1" -lm -o "$vkdisplay"
fi

# vkscene: its GLSL shaders become SPIR-V arrays in a header. glslangValidator from the
# host, else Debian's glslang-tools unpacked into third_party/glslang (no root needed).
vkscene=$root/target/vulkan/vkscene
scsrc=$root/user/vulkan/vkscene.c
shdir=$root/user/vulkan/shaders
shhdr=$root/target/vulkan/vkscene-shaders.h
if [ ! -x "$vkscene" ] || [ "$scsrc" -nt "$vkscene" ] || [ "$shdir/scene.vert" -nt "$vkscene" ] || [ "$shdir/scene.frag" -nt "$vkscene" ]; then
    glslang=$(command -v glslangValidator || true)
    if [ -z "$glslang" ]; then
        gl=$root/third_party/glslang
        if [ ! -x "$gl/usr/bin/glslangValidator" ]; then
            rm -rf "$gl"; mkdir -p "$gl/debs"
            (cd "$gl/debs" && apt-get download glslang-tools >/dev/null) ||
                { echo "install-vulkan: no glslangValidator (apt install glslang-tools)" >&2; exit 1; }
            for d in "$gl"/debs/*.deb; do dpkg-deb -x "$d" "$gl"; done
        fi
        glslang=$gl/usr/bin/glslangValidator
    fi
    : > "$shhdr.tmp"
    for s in vert frag; do
        "$glslang" -V --target-env vulkan1.1 --vn "scene_$s" "$shdir/scene.$s" -o "$shhdr.$s" >/dev/null ||
            { "$glslang" -V "$shdir/scene.$s" -o /dev/null >&2; exit 1; }
        cat "$shhdr.$s" >> "$shhdr.tmp"; rm -f "$shhdr.$s"
    done
    mv "$shhdr.tmp" "$shhdr"
    gcc -O2 -Wall -Wextra -Wno-unused-parameter -I"$hdr/include" -I"$(dirname "$shhdr")" "$scsrc" "$hostlib/libvulkan.so.1" -lm -o "$vkscene"
fi

pkg=$root/third_party/nvidia-vulkan/$ver
nvlib=$pkg/usr/lib/x86_64-linux-gnu
if [ ! -f "$nvlib/libEGL_nvidia.so.$ver" ] || [ ! -f "$pkg/usr/share/glvnd/egl_vendor.d/10_nvidia.json" ]; then
    rm -rf "$pkg"; mkdir -p "$pkg"
    for d in "${debs[@]}"; do dpkg-deb -x "$d" "$pkg"; done
fi
nvfiles=(libGLX_nvidia libnvidia-glcore libnvidia-tls libnvidia-glsi libnvidia-eglcore libnvidia-gpucomp libnvidia-glvkspirv libEGL_nvidia)
for n in "${nvfiles[@]}"; do
    [ -f "$nvlib/$n.so.$ver" ] || { echo "install-vulkan: $n.so.$ver not in the .debs" >&2; exit 1; }
done

exists() { debugfs -R "stat $1" "$img" 2>/dev/null | grep -q "^Inode:"; }
exists lib64/ld-linux-x86-64.so.2 || { echo "install-vulkan: no glibc on $img (tools/install-glibc.sh)" >&2; exit 1; }

# Every host library the programs, the loader and NVIDIA's libraries need (ldd, with
# NVIDIA's own directory first so its libraries resolve to the .deb copies).
declare -A libs=(["$hostlib/libvulkan.so.1"]=1 ["$hostlib/libEGL.so.1"]=1 ["$hostlib/libGLdispatch.so.0"]=1)
for f in /usr/bin/vulkaninfo /usr/bin/vkcube "$vkdisplay" "$vkscene" "$hostlib/libvulkan.so.1" "$hostlib/libEGL.so.1" "${nvfiles[@]/#/$nvlib/}"; do
    [ -f "$f" ] || f=$f.so.$ver
    while read -r path; do
        case $path in "$nvlib"/*) ;; *) libs["$path"]=1 ;; esac
    done < <(LD_LIBRARY_PATH=$nvlib ldd "$f" | awk '/=> \// { print $3 }')
done

size=$(( $(stat -c %s /usr/bin/vulkaninfo) + $(stat -c %s /usr/bin/vkcube) + $(stat -c %s "$vkdisplay") + $(stat -c %s "$vkscene") ))
for n in "${nvfiles[@]}"; do size=$((size + $(stat -c %s "$nvlib/$n.so.$ver"))); done
for l in "${!libs[@]}"; do size=$((size + $(stat -L -c %s "$l"))); done
for n in "${nvfiles[@]}"; do
    exists "lib/x86_64-linux-gnu/$n.so.$ver" && size=$((size - $(stat -c %s "$nvlib/$n.so.$ver")))
done
free=$(( $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Free blocks/ { print $2 }') * $(dumpe2fs -h "$img" 2>/dev/null | awk -F: '/^Block size/ { print $2 }') ))
if [ "$free" -lt $((size + 16 * 1024 * 1024)) ]; then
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
mkd() { exists "$1" || echo "mkdir $1" >> "$cmds"; }
put() { # host-file disk-path mode
    exists "$2" && echo "rm $2" >> "$cmds"
    echo "write $1 $2" >> "$cmds"
    echo "sif $2 mode $3" >> "$cmds"
}
mkd usr; mkd usr/share; mkd usr/share/vulkan; mkd usr/share/vulkan/icd.d; mkd bin
mkd usr/share/glvnd; mkd usr/share/glvnd/egl_vendor.d
for l in "${!libs[@]}"; do put "$(readlink -f "$l")" "lib/x86_64-linux-gnu/$(basename "$l")" 0100644; done
# NVIDIA's libraries are opened by their full versioned names; the ICD manifest names
# libGLX_nvidia.so.0 and glvnd's names libEGL_nvidia.so.0, so those names get the real
# files too (no symlinks needed).
for n in "${nvfiles[@]}"; do put "$nvlib/$n.so.$ver" "lib/x86_64-linux-gnu/$n.so.$ver" 0100644; done
put "$nvlib/libGLX_nvidia.so.$ver" lib/x86_64-linux-gnu/libGLX_nvidia.so.0 0100644
put "$nvlib/libEGL_nvidia.so.$ver" lib/x86_64-linux-gnu/libEGL_nvidia.so.0 0100644
put "$pkg/usr/share/glvnd/egl_vendor.d/10_nvidia.json" usr/share/glvnd/egl_vendor.d/10_nvidia.json 0100644
put "$pkg/usr/share/vulkan/icd.d/nvidia_icd.json" usr/share/vulkan/icd.d/nvidia_icd.json 0100644
put /usr/bin/vulkaninfo bin/vulkaninfo 0100755
put /usr/bin/vkcube bin/vkcube 0100755
put "$vkdisplay" bin/vkdisplay 0100755
put "$vkscene" bin/vkscene 0100755
debugfs -w -f "$cmds" "$img" >/dev/null 2>&1
e2fsck -fn "$img" >/dev/null 2>&1 || { echo "filesystem check failed on $img" >&2; exit 1; }
echo "installed NVIDIA Vulkan $ver + loader, vulkaninfo, vkcube, vkdisplay, vkscene (${#libs[@]} host libraries) into $img"
