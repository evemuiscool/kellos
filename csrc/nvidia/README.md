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
| `unsupported.c` | features this machine doesn't have, answering as Linux's glue does with the matching kernel config off: libspdm crypto (confidential computing), NVLink/NVSwitch, Tegra/SoC display, NUMA/EGM/CXL, cgroups, IMEX, vGPU, crash log, I2C, dma-buf, peer-to-peer, UVM, runtime power management |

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

The firmware must be on the machine: `tools/mkusb.sh` (with `RUSTOS_NVIDIA` set) writes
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

## nvidia-modeset (display core, not linked yet)

`tools/build-nvidia.sh` also builds NVIDIA's display core (the binary part of
`nvidia-modeset.ko`, with the DisplayPort library and NVKMS) into
`target/nvidia/nv-modeset-kernel.o`. Like `nv-kernel.o`, it has only
`.text/.data/.rodata/.bss`: no constructors, TLS or exception tables, even though
the DisplayPort library is C++ (its `new`/`delete` go through `nvkms_alloc`). Its
relocations fit `-mcmodel=kernel`. One symbol, `nvstatusToString`, is defined in both
objects; the script weakens the modeset copy (the code is the same). The undefined
symbols are listed in `target/nvidia/modeset-undefined.txt`.

On Linux, `kernel-open/nvidia-modeset/nvidia-modeset-linux.c` (2.3k lines) provides
these 70 symbols. Our glue will be a port of it:

| Group | Count | Symbols | Plan |
|---|---|---|---|
| Already provided | 14 | retpoline thunks, `memcpy` | same as for `nv-kernel.o` |
| libc-like | 17 | `nvkms_mem*`, `str*`, `[v]snprintf`, `alloc/free`, `usleep`, `get_usec`, `yield`, `log`, `copyin/out` | thin wrappers over the C API |
| Module parameters | 13 | `nvkms_output_rounding_fix`, `disable_hdmi_frl`, `hdmi_deepcolor`, `enable_overlay_layers`, `debug_logging`, ... | constants: Linux's defaults |
| Sync and timers | 11 | `nvkms_sema_*`, `*_ref_ptr`, `inc/dec_ref`, `alloc_timer[_with_ref_ptr]`, `free_timer` | semaphores + `rk_timer_setup`; timer callbacks run on an `nvq` kthread queue, as Linux runs them on `nvkms_kthread_q` |
| RM bridge | 4 | `nvkms_call_rm`, `open_gpu`, `close_gpu`, `enumerate_gpus` | needs our equivalent of `nvidia_get_rm_ops` (`kernel-open/nvidia/nv-modeset-interface.c`): `nvidia_dev_get/put` as functions, `rm_kernel_rmapi_op` (in `nv-kernel.o`), GPU list from `nv-pci.c`, probe/remove callbacks |
| User interface | 7 | `nvkms_open/close/ioctl_from_kapi[_try_pmlock]`, `get_per_open_data`, `event_queue_changed`, `fd_is_nvidia_chardev` | `/dev/nvidia-modeset` (major 195, minor 254): open, ioctl, poll, events |
| Stubbed | 4 | `nvkms_kernel_supports_syncpts`, `syncpt_op`, `register/unregister_backlight` | Tegra host1x sync points: false. ACPI/platform backlight: NULL, as on a desktop GPU |

Kernel features still missing: none. Timers use `rk_timer_setup` + `mod_timer_ns`.
Procfs files and `dma_fence` (only used with Tegra sync points) are left out.
