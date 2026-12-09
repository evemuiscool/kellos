# NVIDIA glue

Our OS layer for the core of NVIDIA's open GPU kernel driver: `nv-kernel.o`, the
resource manager (RM). This is the part NVIDIA builds the same way for every OS. On
Linux, the Linux-specific half is `kernel-open/nvidia/*.c`; this directory is the
rust-os version of that half. It is written against our C API (`csrc/include/rustos`)
and NVIDIA's kernel-interface headers (`kernel-open/common/inc`).

## Building

```
tools/build-nvidia.sh            # pinned 610.43.02: clone, build nv-kernel.o, copy GSP firmware
RUSTOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o cargo run      # or cargo test --test nvidia
```

The version is pinned: `nv-kernel.o`, `gsp_tu10x.bin` and NVIDIA's user-space GL/Vulkan
libraries must all be the same release. 610.43.02 is what the development host runs, so
its `/lib/firmware/nvidia/610.43.02` already has the firmware. The script falls back to
extracting it from NVIDIA's `.run` package.

Without `RUSTOS_NVIDIA` none of this is compiled, and the kernel is unchanged.

`build.rs` compiles `csrc/nvidia/*.c` with `-DNVRM -D__KERNEL__ -DNV_KERNEL_INTERFACE_LAYER`
(as NVIDIA's Kbuild does). `include/` has the shims NVIDIA's headers want on Linux:
empty `conftest/*.h`, and `linux/{stddef,types}.h`. `NV_LINUX` stays defined, because
`nv-kernel.o` was built with it and struct layouts must match.

**Unimplemented symbols**: every symbol `nv-kernel.o` needs that the glue does not
define gets a weak stub (generated `nvidia-stubs.S`). The stub panics with the
symbol's name, so the kernel always links, and running it shows what to write next.
The current list is written to `target/nvidia/missing.txt` on each build.

`nv-kernel.o` is entered from `nvidia_init_module` (`nv.c`, a `module_init`), which
calls `rm_init_rm()`. This works in QEMU without a GPU: RM's core initialises (the
registry, debug, the system/OS objects, the GPU manager). `tests/nvidia.rs` checks it.

## Status (610.43.02: 416 symbols needed, 125 provided)

| file | provides |
|---|---|
| `nv.c` | driver entry, `nv_printf`/`out_string` (line-buffered into printk), retpoline thunks, `nv_parms` (from NVIDIA's `nv-reg.h`), panicking stub target |
| `os-interface.c` | memory, user copies, strings, mutex/semaphore/rwlock/spinlock, time and delays, CPUs, port I/O, `os_map_kernel_space` (ioremap), registry init, debug |
| `platform.c` | ACPI RSDP, SMBIOS entry point, chassis and power-management queries |
| `acpi.c` | ACPI methods: all `NV_ERR_NOT_SUPPORTED` (no AML interpreter), as NVIDIA's own glue on a kernel without ACPI events |

The other 291 symbols, by what they need:

| group | count | plan |
|---|---|---|
| libspdm crypto (SPDM attestation for confidential computing, Hopper and later) | 71 | stub as unsupported |
| NVSwitch, NVLink | 53 | stub as unsupported (single GPU, no NVLink bridge) |
| Tegra/SoC: BPMP, DCE IPC, IMP, clocks, syncpoints, SMMU, backlight, platform devices | ~25 | stub as unsupported (we target a PCIe dGPU) |
| NUMA, EGM, CXL, IMEX channels, cgroups, vGPU, crash log | ~20 | stub as unsupported |
| **GPU bring-up**: adapter/ctl state, `os_pci_*`, `nv_alloc_pages`/kernel mappings, DMA mapping (`nv_dma_*`), firmware loading (`nv_get_firmware`), work queues, wait queues, RC/nano timers, interrupts | ~70 | next: the PCI probe path (`nv_pci_probe` → `rm_init_private_state` → `rm_init_adapter`), testable only on the RTX 2080 Ti on bare metal |
| **User interface**: `/dev/nvidiactl` and `/dev/nvidia0` file state, ioctls, mmap of GPU/system memory, `pin_user_pages` (`os_lock_user_pages`), events, capability fds, temp files | ~45 | `/dev/nvidiactl` works without a GPU, so its ioctl path (client alloc, version query) can be tested in QEMU first |

RM does not need the hardware-specific Linux code paths it would use on other GPUs
(Tegra, NVSwitch, SPDM), but `nv-kernel.o` still references them. Stubbing them as
"not supported" mirrors what Linux's glue returns when a feature's kernel config is
off.
