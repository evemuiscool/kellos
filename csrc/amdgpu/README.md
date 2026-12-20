# AMD GPUs: Linux's amdgpu on Kellos

Linux 6.12's `amdgpu` (with DRM, TTM, the GPU scheduler and AMD's Display Core), compiled
unmodified but for three small patches, on glue that gives it the Linux it expects.

**Not yet tried on an AMD card.** There is none on the development machine and QEMU has
none. What is tested (`cargo test --test amdgpu`) is everything around it: Linux's `bochs`
driver drives QEMU's displays through the same DRM core, TTM, atomic modesetting and glue,
and amdgpu itself registers with PCI and finds no card.

## Building

    tools/build-amdgpu.sh                                     # fetches Linux, makes target/amdgpu/linux.o
    KELLOS_AMDGPU=$PWD/target/amdgpu/linux.o cargo build      # a kernel with it
    tools/build.sh --amdgpu                                   # or all of it: boot image with firmware

The image takes the firmware from the host's `/lib/firmware/amdgpu` (Debian:
`firmware-amd-graphics`), or from `KELLOS_AMDGPU_FW`. `KELLOS_NVIDIA` can be set too.

## How it fits together

- `linux/lk_*.c` is compiled inside the Linux tree and implements the Linux functions the
  driver calls: memory and `struct page`, tasks and locks, workqueues, timers, PCI and
  interrupts, files and dma-bufs, i2c, firmware.
- `shim.c` is compiled with Kellos's headers. The two sides only share `kl.h`: `kl_*`
  functions with plain C types.
- `linux/lk_fbdev.c` moves the console and `/dev/fb0` from the firmware's framebuffer to a
  buffer of the driver's, and back on screen when the last DRM program exits.
- `patches/`: per-CPU data without `%gs`; the console hook; the VBIOS from the ACPI `VFCT`
  table (integrated GPUs).
- All of Linux's symbols are local to `linux.o` except `kellos_*`.
- Programs get `/dev/dri/card*` and `renderD*`.

## Trying it on a card

Boot a stick from `tools/build.sh --amdgpu` and read the log back with `sudo tools/usblog.py`.
`[firmware] ... not found` names a missing firmware file. If the driver hasn't come up after
60 s, booting goes on without it.

## Not there

- No sysfs, which Mesa's libdrm uses to identify a card: no OpenGL or Vulkan on AMD yet.
- No ROCm/KFD, no user-pointer buffers, no GCN 1 and 2 cards (SI, CIK).
- No suspend, no GPU reset through PCI, no BAR resizing, no PCIe atomics, no hwmon or
  backlight control.
- Module parameters can't be set.
- The GUI draws through `/dev/fb0`, not through DRM.
