# C in the kernel

Freestanding C code linked into the rust-os kernel. It exists so that large portable C
code bases written for other kernels can be brought in with an OS layer of our own.
The main target is the OS-independent core of NVIDIA's open-gpu-kernel-modules
(`nv-kernel.o`), on the way to accelerated 3D graphics on the RTX 2080 Ti.

```
csrc/
  include/rustos/   the kernel C API: types.h kernel.h io.h pci.h fs.h
  include/uapi/     ioctl interfaces shared with user programs (no kernel types)
  include/*.h       string.h, limits.h (there is no libc)
  lib/              C runtime: vsprintf, string, mutex/semaphore/completion, printk,
                    libgcc helpers, the ABI layout table
  drivers/          C drivers (edu.c: QEMU's edu device, the reference driver)
  tests/            self-tests called from tests/kernel_c*.rs
  nvidia/           glue for NVIDIA's nv-kernel.o, only with RUSTOS_NVIDIA (nvidia/README.md)
```

The Rust half is `src/kc/` (`mod.rs` init/logging/time, `mem.rs`, `sync.rs`, `pci.rs`,
`chrdev.rs`). Functions named `rk_*` are Rust; the headers wrap them in Linux names.

## Building

`build.rs` compiles every `.c` in `lib/`, `drivers/` and `tests/` with gcc and archives
them into `libkc.a`, which is linked `--whole-archive` into every kernel image (the main
kernel and each test binary). Unreferenced functions are still dropped by
`--gc-sections`; init-call entries are kept with `__attribute__((retain))`.

Flags (as Linux and NVIDIA build kernel objects):

| flag | why |
|---|---|
| `-mcmodel=kernel -fno-pic -fno-pie` | the kernel is linked at 0xFFFF_FFFF_8000_0000 (top 2 GiB) |
| `-mno-red-zone` | interrupts push onto the current stack |
| `-mgeneral-regs-only -mno-sse -mno-80387` | the kernel never saves FPU/SIMD state for itself: any float use is a compile error |
| `-fstack-protector-strong -mstack-protector-guard=global` | canaries against `__stack_chk_guard` (randomised at boot), not `%fs:0x28` |
| `-fno-omit-frame-pointer`, `-g` | backtraces and addr2line |
| `-fno-common -fno-strict-aliasing -fno-delete-null-pointer-checks` | Linux's kernel C dialect |
| `-ffunction-sections -fdata-sections` | so unused code is collected |
| `-Wall -Wextra -Werror` | our own code only (prebuilt objects aren't recompiled) |

`RUSTOS_KC_CFLAGS="..."` appends flags. **Prebuilt objects**: `RUSTOS_KC_OBJECTS="a.o
b.o"` links relocatable objects built elsewhere (e.g. `ld -r` output such as
`nv-kernel.o`), compiled with the same code model and ABI flags. Their `module_init`
calls run like ours.

## The API

Linux names and semantics wherever they are unambiguous, so ported glue code reads
naturally. Where Linux uses jiffies, the names say the unit: `mod_timer_ns`,
`wait_event_timeout_ms`, `schedule_delayed_work_ms`, `wait_for_completion_timeout_ms`
(these return 0 or `-ETIMEDOUT`, not "jiffies left").

- **Logging**: `printk` with `KERN_*` levels, `pr_*`, `dev_*`, `panic`, `BUG_ON`, `WARN_ON`.
  Output goes to the serial console and the kernel log (`dmesg`).
- **Memory**: `kmalloc`/`kzalloc`/`kcalloc`/`krealloc`/`kfree` (16-byte aligned, any
  context), `vmalloc`/`vfree`, `kvmalloc`, `__get_free_pages`/`free_pages` (contiguous,
  `GFP_DMA32` below 4 GiB), `virt_to_phys` (any mapped kernel address), `phys_to_virt`.
- **Locks**: `spinlock_t` is the kernel's own spinlock word (recursion and
  sleep-while-held are caught); `struct mutex`, `struct semaphore`, `struct rw_semaphore` (writer-preferring), `struct completion`
  are C (lib/sync.c) on top of wait queues. Atomics, bit ops and barriers are GCC
  builtins. **Busy-waits must call `cpu_relax()`**: it answers TLB shootdowns.
- **Sleeping**: `wait_queue_head_t` + `wait_event*` macros (any C condition
  expression; the prepare-then-test protocol makes lost wakeups impossible). A zeroed
  queue is valid; free the kernel object with `destroy_waitqueue_head` when the memory
  holding it goes away.
- **Time**: `ktime_get_ns`, `ktime_get_real_ns`, `jiffies` (HZ 100), `udelay`/`mdelay`
  (busy), `msleep`/`usleep_range` (sleep).
- **Deferred work**: `timer_list` (callbacks in softirq context), `work_struct` and
  `delayed_work` (kernel worker threads, may sleep), `kthread_run[_on_cpu]`/`kthread_stop`,
  `on_each_cpu`.
- **PCI**: `pci_register_driver` with ID tables, config space (real 1/2/4-byte cycles),
  capabilities, `pci_enable_device`/`pci_set_master`, BAR resources, `pci_iomap[_wc]`,
  `pci_get_device`/`pci_get_class`/`pci_get_domain_bus_and_slot`. One `struct pci_dev`
  per function, never freed.
- **Interrupts**: `pci_alloc_irq_vectors` (MSI-X, MSI, INTx), `pci_irq_vector`,
  `request_irq`/`free_irq` (shared handlers, dev_id), `disable_irq`/`enable_irq`/
  `synchronize_irq`. Handlers run in hard-IRQ context on CPU 0.
- **DMA** (no IOMMU, bus address = physical): `dma_set_mask_and_coherent`,
  `dma_alloc_coherent` (honours masks below 32 bits too), `dma_map_single`,
  `dma_mmap_coherent`.
- **MMIO and ports**: `ioremap[_wc|_uc|_cache]`, `readl`/`writel`..., `inb`/`outb`...,
  `clflush_cache_range`, `wbinvd`.
- **Devices for user space**: `register_chrdev` (dynamic majors from 254 down) with a
  `file_operations` of open/release/read/write/unlocked_ioctl/mmap/poll,
  `rk_devfs_create` for the /dev node, `copy_to_user`/`copy_from_user`/`get_user`/
  `put_user` (kernel addresses work too, like `set_fs(KERNEL_DS)`), `remap_pfn_range`
  with `pgprot_noncached`/`pgprot_writecombine`, `poll_wait`, `_IOWR` & co.
  `fget(fd)`/`fput` turn an fd the caller passed in an ioctl into the `struct file`
  of a C character device (NULL for any other kind of file).
- **Mappings with a fault hook**: mmap runs as on Linux, with `vm_start` known and
  the mmap lock held, and may set `vma->vm_ops` (`open`/`close`/`fault`/
  `page_mkwrite`) instead of mapping up front: `fault(struct vm_fault *)` sets
  `vmf->pfn` and returns `RK_FAULT_PFN`, or maps pages itself (`vm_insert_page`, with
  write access from `vm_page_prot`) and returns `RK_FAULT_NOPAGE`. The
  `vm_area_struct` is one object per VMA for its lifetime (`vm_file`, `vm_mm`); `open`
  runs for each fork copy and split piece (as Linux's `__split_vma`: before the
  original shrinks), `close` for each that goes. `rk_unmap_vmas` and
  `unmap_mapping_range` (by the file's `f_mapping`) unmap a driver's pages in every
  process without taking any mmap lock (revocation).
- **User pages**: `rk_pin_user_pages`/`rk_unpin_user_page` (Linux's
  `pin_user_pages(FOLL_LONGTERM)`: pinned frames outlive the process's mapping),
  `rk_follow_pfn` (the frame behind a device mapping), `rk_is_ram`.
- **Init calls**: `module_init(fn)` (and `core_`/`subsys_`/`device_`/`late_initcall`)
  run from `kc::init()` at boot, after the scheduler, PCI and the VFS are up.

### ABI checks

Every struct shared between C and Rust is listed in `rk_c_layout` (lib/runtime.c) and
mirrored `#[repr(C)]` in `src/kc`. `kc::init` compares sizes and offsets at boot and
panics on a mismatch, so an edit to one side that breaks the other fails at once.

### Context rules

C code obeys the same rules as Rust code (see `src/sync/mod.rs`): no sleeping in IRQ
handlers, timer callbacks or under a spinlock (`might_sleep` panics with the reason);
spinlocks an IRQ handler takes use `spin_lock_irqsave`. A C stack overrun panics in
`__stack_chk_fail`.

## Not yet

- Floating point / SIMD in kernel C (`kernel_fpu_begin`/`end`): needs the kernel to
  save the interrupted task's FPU state. NVIDIA's core doesn't use it.
- An IOMMU (DMA addresses are physical), scatter-gather lists for C, `pin_user_pages`.
- Loadable modules: everything is linked into the kernel image.
- Threaded IRQ handlers, `kref`/`list_head` helpers, `idr`, per-CPU variables.

## Tests

`tests/kernel_c.rs` (4 CPUs) and `kernel_c_up` (1 CPU): the C self-tests, then the edu
driver driven from user space by `user/c/edutest.c` (factorial and DMA completed by
MSI interrupts, MMIO and DMA buffer mmap, a fault-hook mapping (refault after
revocation, fork, munmap splits), pinned user pages, `follow_pfn`, poll, errors), then
remove + probe again.
`tests/kernel_c_canary.rs`: a C buffer overrun is caught by the stack protector.
`tests/kernel_c_might_sleep.rs`: a C sleep under a spinlock panics.
