# NVIDIA glue

Our OS layer for the core of NVIDIA's open GPU kernel driver: `nv-kernel.o`, the
resource manager (RM). This is the part NVIDIA builds the same way for every OS. On
Linux, the Linux-specific half is `kernel-open/nvidia/*.c`; this directory is the
kellos version of that half. It is written against our C API (`csrc/include/kellos`)
and NVIDIA's kernel-interface headers (`kernel-open/common/inc`).

## Building

```
tools/build-nvidia.sh            # pinned 610.43.02: copy the prebuilt files from third_party/nvidia
KELLOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o cargo run      # or cargo test --test nvidia
```

The version is pinned: `nv-kernel.o`, `gsp_tu10x.bin` and NVIDIA's user-space GL/Vulkan
libraries must all be the same release. 610.43.02 is what the development host runs, so
its `/lib/firmware/nvidia/610.43.02` already has the firmware.

The built objects, the firmware and the NVIDIA headers and sources we compile against are
in the repository (`third_party/nvidia`, see its README for licences), so nothing has to
be downloaded and this works on Kellos itself. `tools/build-nvidia.sh --from-source` clones
and builds NVIDIA's repository instead (firmware from the host, or extracted from NVIDIA's
`.run` package); `--update-prebuilt` also refreshes `third_party/nvidia`.

Without `KELLOS_NVIDIA` none of this is compiled, and the kernel is unchanged.

`build.rs` compiles `csrc/nvidia/*.c` with `-DNVRM -D__KERNEL__ -DNV_KERNEL_INTERFACE_LAYER`
(as NVIDIA's Kbuild does). `include/` has the shims NVIDIA's headers want on Linux:
empty `conftest/*.h`, and `linux/{stddef,types}.h`. `NV_LINUX` stays defined, because
`nv-kernel.o` was built with it and struct layouts must match.

**Unimplemented symbols**: every symbol `nv-kernel.o` needs that the glue does not
define gets a weak stub (generated `nvidia-stubs.S`). The stub panics with the
symbol's name, so the kernel always links, and running it shows what to write next.
The current list is written to `target/nvidia/missing.txt` on each build.

`nv-kernel.o` is entered from `nvidia_init_module` (`nv.c`, a `module_init`): it makes
the capability root, calls `rm_init_rm()`, sets up the control device's state and
registers major 195 with `/dev/nvidiactl`. This works in QEMU without a GPU: RM's core
initialises (the registry, debug, the system/OS objects, the GPU manager) and user
space can talk to it. `tests/nvidia.rs` checks both, running `user/c/nvctl.c`: the
version check, the GPU list, an RM client (`NV01_ROOT_CLIENT`), the control call
`NV0000_CTRL_CMD_SYSTEM_GET_BUILD_VERSION_V2` (must answer the pinned version), error
statuses, freeing, and cleanup on close. `nvctl` is built against NVIDIA's own ioctl
headers, so struct layouts are theirs.

## Status (610.43.02: 416 symbols needed, all provided)

| file | provides |
|---|---|
| `nv.c` | driver entry, `nv_printf`/`out_string` (line-buffered into printk), retpoline thunks, `nv_parms` (from NVIDIA's `nv-reg.h`), panicking stub target |
| `nv-chrdev.c` | major 195: `/dev/nvidiactl` open/release/ioctl/poll, control-device state, per-file state, event queue (`nv_post_event`/`nv_get_event`), fd lookup (`nv_get_file_private`) |
| `nv-caps.c` | the capability tree (`/driver/nvidia/capabilities`, Linux's paths and minors), in memory only: no `/proc` entries or `nvidia-caps` device nodes yet |
| `os-interface.c` | memory, user copies, strings, mutex/semaphore/rwlock/spinlock, wait queues, time and delays, CPUs, port I/O, `os_map_kernel_space` (ioremap), process identity, registry init, debug |
| `platform.c` | ACPI RSDP, SMBIOS entry point, chassis and power-management queries |
| `acpi.c` | ACPI methods: all `NV_ERR_NOT_SUPPORTED` (no AML interpreter), as NVIDIA's own glue on a kernel without ACPI events |
| `unsupported.c` | features this machine doesn't have, answering as Linux's glue does with the matching kernel config off: libspdm crypto (confidential computing), NVLink/NVSwitch, Tegra/SoC display, NUMA/EGM/CXL, cgroups, IMEX, vGPU, crash log, I2C, dma-buf, peer-to-peer, runtime power management |
| `nv-uvm-interface.c` | with `KELLOS_NVIDIA_UVM=1`: NVIDIA's own `nv_uvm_interface.c` (the `nvUvmInterface*` calls nvidia-uvm makes into RM, UVM's interrupt top half) plus finding and holding a GPU by UUID (Linux's `nvidia_dev_get_uuid` & co.); see `csrc/nvidia-uvm/README.md`. Otherwise RM's UVM hooks are no-ops |

**ioctls** (`nv-chrdev.c`, after Linux's `nvidia_ioctl`): the argument is copied in
(through `NV_ESC_IOCTL_XFER_CMD` when it is larger than an ioctl number can describe),
the OS-side escapes are answered by the glue (`CHECK_VERSION_STR` via
`rm_perform_version_check`, `CARD_INFO` (empty), `ATTACH_GPUS_TO_FD` (only zero IDs),
`SYS_PARAMS`, `WAIT_OPEN_COMPLETE`; the GPU-only escapes fail with `EINVAL`), and
everything else goes to `rm_ioctl()`. The argument is copied back even on failure,
since RM reports its status inside it. Not ported yet: deferred opens of GPU devices
(Linux opens a GPU in a kthread when another open holds it) and the system
power-management lock around each ioctl.

**GPU bring-up** (works on the RTX 2080 Ti on bare metal: GSP boots in about 1.3 s): the first open of `/dev/nvidiaN`, or
attaching the GPU to a control file (`NV_ESC_ATTACH_GPUS_TO_FD`), runs `nv-gpu.c`'s
port of Linux's `nv_start_device`: MSI (INTx fallback) with `rm_isr` as the handler,
kernel threads for the two bottom halves and the GPU's work queue, then
`rm_init_adapter` (GSP boot on Turing). The last close runs `nv_stop_device`. Each step
is logged with its duration (on bare metal: to the USB stick). `nvctl` then allocates
`NV01_DEVICE_0` + `NV20_SUBDEVICE_0` and prints the GPU's name and memory size.

| file | provides |
|---|---|
| `nv-gpu.c` | GPU start/stop, interrupt top half, bottom halves, user-mapping revocation state, `nv_match_gpu_os_info` |
| `nv-vm.c` | `nv_alloc_pages` (contiguous or in `page_size` chunks, zeroed; non-WB types switch the physical-map alias to UC as Linux's `set_memory_uc`), registered pages (user, physical, aliased; one record type, `nv_sysmem_t`, Linux's `nv_alloc_t`, reference-counted so user mappings outlive RM's free), kernel mappings (`vmap`, or `ioremap` for device pages), DMA mapping (no IOMMU: device address = physical, checked against the DMA mask), `nv_get_firmware` (`request_firmware`: `/lib/firmware`, then `/disk/lib/firmware`) |
| `nv-mmap.c` | user mappings: mapping contexts (`nv_add_mapping_context_to_file`), `mmap` of `/dev/nvidiaN` (BAR ranges: registers UC, BAR1 WC) and `/dev/nvidiactl` (system memory), pages provided by the VMA's fault hook; revocation (`nv_revoke_gpu_mappings`); pinned user pages (`os_lock_user_pages` on `rk_pin_user_pages`), `os_lookup_user_io_memory` |
| `nv-queue.c` | kernel-thread queues (Linux's `nv_kthread_q`), `os_queue_work_item`/flush, the 1 s RC timer, nano timers |
| `nv-selftest.c` | `rk_nv_glue_selftest`, run by `tests/nvidia.rs`: allocations of every kind, mappings across pages, DMA limits, queues, firmware errors |

The firmware must be on the machine: `tools/mkusb.sh` (with `KELLOS_NVIDIA` set) writes
`target/nvidia/{gsp,ucodes}_*.bin` into the ramdisk under
`/lib/firmware/nvidia/<version>/`.

**User mappings** (`nv-mmap.c`), as on Linux in two steps: `NV_ESC_RM_MAP_MEMORY`
names a fresh fd of ours, RM records on it what may be mapped, and user space
`mmap()`s that fd at offset 0. Pages are provided by the VMA's fault hook (`vm_ops`
in our C API) rather than up front, so revocation is just unmapping. `nvctl` tests it
on the GPU: 1 MiB of video memory and 64 KiB of system memory, each mapped, written,
unmapped, mapped again and checked.

Not supported (they fail as on a Linux kernel without the feature): `nv_register_sgt`
(dma-buf imports), NUMA-onlined GPU memory, runtime power management (so RM never
revokes mappings in practice).

## nvidia-modeset (NVKMS, the display core)

`tools/build-nvidia.sh` also builds NVIDIA's display core (the binary part of
`nvidia-modeset.ko`, with the DisplayPort library and NVKMS) into
`target/nvidia/nv-modeset-kernel.o`. When that file is next to `KELLOS_NVIDIA`'s,
`build.rs` links it too, with its glue `csrc/nvidia-modeset/*.c` (compiled with
NVIDIA's `kernel-open/nvidia-modeset` headers as well), and sets cfg
`kellos_nvidia_modeset`.

Like `nv-kernel.o`, it has only `.text/.data/.rodata/.bss`: no constructors, TLS or
exception tables, even though the DisplayPort library is C++ (its `new`/`delete` go
through `nvkms_alloc`). One symbol, `nvstatusToString`, is defined in both objects;
the script weakens the modeset copy (the code is the same). It also needs the
`rbp`/`rsi`/`rdi` retpoline thunks, which `nv.c` now defines.

It needs 70 symbols, all provided:

| Group | Count | Where |
|---|---|---|
| retpoline thunks, `memcpy` | 14 | `nv.c`, Rust's compiler_builtins |
| libc-like (`nvkms_mem*`, `str*`, `[v]snprintf`, `alloc/free`, `usleep`, `get_usec`, `yield`, `log`, `copyin/out`) | 17 | `nvidia-modeset-glue.c` |
| module parameters | 13 | constants: Linux's defaults |
| semaphores, `ref_ptr`s, timers | 11 | timers fire in softirq context and run the NVKMS callback on an `nvq` kthread queue, as Linux does |
| RM bridge (`nvkms_call_rm`, `open/close_gpu`, `enumerate_gpus`) | 4 | through `nvidia_get_rm_ops` (`nv-modeset-interface.c`): `rm_kernel_rmapi_op`, the GPU list, and `nvidia_dev_get/put` (the first opener brings the GPU up, as for `/dev/nvidiaN`) |
| `/dev/nvidia-modeset` and in-kernel clients | 7 | `nvidia-modeset-glue.c` |
| Tegra sync points, backlight | 4 | unsupported (false / NULL) |

**Loading.** `late_initcall`, so after nvidia's `module_init`; skipped when RM didn't
load. It is never unloaded.

**`/dev/nvidia-modeset`** is 195:254. Our C char devices are registered per major,
and 195 is `nvidia_fops`, so `nv-chrdev.c` forwards every operation on minor 254 to
NVKMS's ops (`nv_register_modeset_fops`). Those files hold NVKMS's per-open state,
not an `nv_file_t`: `nv_get_file_private` and `nv_match_gpu_os_info` reject them.
The one ioctl, `NVKMS_IOCTL_CMD`, carries the real command and the address of its
parameters. A failed command returns `-EPERM` with its reply still copied out (as on
Linux: `ALLOC_DEVICE` reports why in `reply.status`).

**Testing.** `user/c/nvkms.c` (built against NVKMS's API headers) allocates an NVKMS
device for the first GPU (RM device instance 0), lists the disps, connectors and
display devices, and for each connected monitor its EDID summary and valid modes.
In QEMU there is no GPU: `tests/nvidia.rs` checks that NVKMS loads, refuses a wrong
version and a short parameter block, answers `NO_HARDWARE_AVAILABLE`, and leaks
nothing over repeated runs.

Left out: procfs files, the configuration file, `dma_fence`, suspend/resume (the
PM lock is kept but never write-locked), and nvidia-drm (the KAPI entry points exist
but nothing uses them).
