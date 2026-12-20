#!/usr/bin/env bash
# Linux's amdgpu (with DRM core, TTM, drm_sched, the display helpers and AMD's Display
# Core) for kellos, built by Linux's own Kbuild:
#   tools/build-amdgpu.sh  ->  target/amdgpu/linux.o        (link with KELLOS_AMDGPU=that path)
#                              target/amdgpu/undefined.txt  (what kellos must provide)
#
# One relocatable object holds amdgpu, the parts of Linux's library it uses (xarray,
# idr, rbtree, scatterlist, vsprintf, ...) and our Linux-side glue (csrc/amdgpu/linux,
# compiled in the Linux tree as kellos/). Every symbol it defines is made local except
# kellos_*: the Linux side has its own memcpy, printk, kmalloc and never clashes with
# kellos's. What it still needs comes from csrc/amdgpu/shim.c (the kellos side,
# kl_* functions) and, until written, panicking weak stubs that build.rs generates.
#
# The Linux tree is a shallow clone of linux-stable at LINUX_TAG in third_party/linux,
# with csrc/amdgpu/patches applied (per-CPU data without %gs). Configuration:
# allnoconfig + csrc/amdgpu/kellos.config. Needs flex, bison and libelf headers: on a
# Debian host without them they are fetched with apt-get download (no root) into
# target/amdgpu/hosttools.
set -euo pipefail
LINUX_TAG=${LINUX_TAG:-v6.12.122}
root=$(cd "$(dirname "$0")/.." && pwd)
src=$root/third_party/linux
out=$root/target/amdgpu
b=$out/build
glue=$root/csrc/amdgpu
jobs=${JOBS:-$(nproc)}
mkdir -p "$out" "$b"

# --- host tools ---------------------------------------------------------------------
ht=$out/hosttools/root
if ! command -v flex >/dev/null || ! command -v bison >/dev/null || ! [ -e /usr/include/libelf.h ]; then
    if [ ! -x "$ht/usr/bin/flex" ]; then
        mkdir -p "$out/hosttools" && (cd "$out/hosttools" &&
            apt-get download flex bison libfl2 m4 libelf-dev zlib1g-dev libzstd-dev >/dev/null &&
            for d in *.deb; do dpkg -x "$d" root; done)
        l=$ht/usr/lib/x86_64-linux-gnu
        rm -f "$l"/*.a
        ln -sf /usr/lib/x86_64-linux-gnu/libelf.so.1 "$l/libelf.so"
        ln -sf /usr/lib/x86_64-linux-gnu/libz.so.1 "$l/libz.so"
        ln -sf /usr/lib/x86_64-linux-gnu/libzstd.so.1 "$l/libzstd.so"
    fi
    export PATH=$ht/usr/bin:$PATH M4=$ht/usr/bin/m4 BISON_PKGDATADIR=$ht/usr/share/bison
    export LD_LIBRARY_PATH=$ht/usr/lib/x86_64-linux-gnu C_INCLUDE_PATH=$ht/usr/include LIBRARY_PATH=$ht/usr/lib/x86_64-linux-gnu
fi

# --- source -------------------------------------------------------------------------
if [ ! -d "$src/.git" ] || [ "$(git -C "$src" describe --tags 2>/dev/null)" != "$LINUX_TAG" ]; then
    rm -rf "$src"
    git clone -q --depth 1 --branch "$LINUX_TAG" \
        https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git "$src"
fi
for p in "$glue"/patches/*.patch; do
    if git -C "$src" apply --check "$p" 2>/dev/null; then git -C "$src" apply "$p"
    elif ! git -C "$src" apply --check -R "$p" 2>/dev/null; then echo "build-amdgpu: $p does not apply" >&2; exit 1; fi
done
ln -sfn "$glue/linux" "$src/kellos"

# --- configure ----------------------------------------------------------------------
kmake() { make -C "$src" O="$b" KCPPFLAGS=-DKELLOS_LINUX "$@"; }
if [ ! -f "$b/.config" ] || [ "$glue/kellos.config" -nt "$b/.config" ]; then
    kmake -s allnoconfig >/dev/null
    "$src/scripts/kconfig/merge_config.sh" -m -O "$b" "$b/.config" "$glue/kellos.config" >/dev/null
    kmake -s olddefconfig
fi

# --- build --------------------------------------------------------------------------
# Linux library code used as is. Directories build into built-in.a; single objects
# are listed here. (hweight: the x86 one, not lib/hweight.c: inline asm calls it and expects
# every register but rax back.)
LIBOBJS="lib/xarray.o lib/idr.o lib/radix-tree.o lib/rbtree.o lib/scatterlist.o lib/sort.o
 lib/list_sort.o lib/bitmap.o lib/bitmap-str.o lib/find_bit.o lib/ctype.o
 lib/string.o lib/string_helpers.o lib/kstrtox.o lib/vsprintf.o lib/kasprintf.o
 lib/hexdump.o lib/bug.o lib/ratelimit.o lib/seq_buf.o lib/llist.o lib/refcount.o
 lib/uuid.o lib/errname.o lib/math/gcd.o lib/dec_and_lock.o lib/cmdline.o
 kernel/time/timeconv.o arch/x86/lib/iomem.o arch/x86/lib/cpu.o arch/x86/lib/hweight.o
 drivers/video/hdmi.o drivers/i2c/algos/i2c-algo-bit.o
 arch/x86/lib/memcpy_64.o arch/x86/lib/memset_64.o arch/x86/lib/memmove_64.o
 arch/x86/lib/clear_page_64.o arch/x86/lib/copy_page_64.o"
DIRS="drivers/gpu/ drivers/dma-buf/"
# Our glue, as single objects (Kbuild only builds directories it knows of).
LIBOBJS="$LIBOBJS $(cd "$glue/linux" && find . -maxdepth 1 -name '*.[cS]' | sort | sed 's|^\./\(.*\)\.[cS]$|kellos/\1.o|')"
kmake -j"$jobs" prepare >"$out/build.log" 2>&1 &&
kmake -j"$jobs" $DIRS >>"$out/build.log" 2>&1 ||
    { grep -E "error|\*\*\*" "$out/build.log" | head -40; exit 1; }
# Single objects, one make per directory and -j1: Kbuild builds a file once per
# target that names its directory, in parallel, and the copies race.
for d in $(for o in $LIBOBJS; do dirname "$o"; done | sort -u); do
    kmake -j1 $(for o in $LIBOBJS; do [ "$(dirname "$o")" = "$d" ] && echo "$o"; done) >>"$out/build.log" 2>&1 ||
        { grep -E "error|\*\*\*" "$out/build.log" | head -40; exit 1; }
done

# --- one object, Linux names kept to itself -----------------------------------------
objs=()
for d in $DIRS; do objs+=("$b/${d}built-in.a"); done
for o in $LIBOBJS; do objs+=("$b/$o"); done
# The tables Linux finds through its vmlinux.lds, bounded by symbols that live in the same
# section: the references to them keep the tables through the kernel's --gc-sections.
cat >"$out/linux.lds" <<'LDS'
SECTIONS {
    linux_initcalls 0 : ALIGN(8) {
        kellos_linux_initcalls_start = .;
        *(.initcallearly.init) *(.initcall0.init) *(.initcall0s.init) *(.initcall1.init) *(.initcall1s.init)
        *(.initcall2.init) *(.initcall2s.init) *(.initcall3.init) *(.initcall3s.init)
        *(.initcall4.init) *(.initcall4s.init) *(.initcall5.init) *(.initcall5s.init)
        *(.initcall6.init) *(.initcall6s.init) *(.initcall7.init) *(.initcall7s.init)
        kellos_linux_initcalls_end = .;
    }
    linux_bug_table 0 : ALIGN(8) { __start___bug_table = .; *(__bug_table) __stop___bug_table = .; }
    linux_percpu 0 : ALIGN(4096) {
        kellos_linux_percpu_start = .;
        *(.data..percpu) *(.data..percpu..*)
        kellos_linux_percpu_end = .;
    }
}
LDS
ld -r -T "$out/linux.lds" -o "$out/linux-raw.o" --whole-archive "${objs[@]}"
nm --defined-only -g "$out/linux-raw.o" | awk '$3 !~ /^kellos_/ {print $3}' | sort -u >"$out/localize.txt"
objcopy --remove-section=.export_symbol --remove-section=.modinfo --remove-section='.discard.*' \
    --remove-section=.rela.export_symbol --remove-section='.rela.discard.*' \
    --localize-symbols="$out/localize.txt" "$out/linux-raw.o" "$out/linux.o"
nm -u "$out/linux.o" | awk '{print $2}' | sort -u >"$out/undefined.txt"
echo "linux $LINUX_TAG: $out/linux.o ($(wc -l <"$out/undefined.txt") undefined symbols, $out/undefined.txt)"
