# nvidia-uvm

NVIDIA's Unified Memory driver (`kernel-open/nvidia-uvm`, the module CUDA needs) built
into the kernel with `RUSTOS_NVIDIA_UVM=1` (on top of `RUSTOS_NVIDIA=...`):

    RUSTOS_NVIDIA=$PWD/target/nvidia/nv-kernel.o RUSTOS_NVIDIA_UVM=1 cargo build

Unlike RM (`nv-kernel.o`) there is no prebuilt core: all of UVM is Linux kernel code,
about 110 files. `build.rs` compiles them unchanged, from the list in NVIDIA's
`nvidia-uvm-sources.Kbuild` (less `nvstatus.c`, which `nv-kernel.o` has), against a
Linux API made for them:

| file | provides |
|---|---|
| `include/uvm-os.h` | the Linux kernel API as UVM uses it, on top of our kernel C API (`csrc/include/rustos`). Every `<linux/*.h>`/`<asm/*.h>` UVM includes is a one-line header including it |
| `include/conftest/*.h` | the conftest answers (what Linux 6.x has) |
| `include/nv-linux.h` | the part of NVIDIA's `nv-linux.h` UVM uses |
| `uvm-os.c` | the out-of-line rest: bitmaps, rbtree, radix tree (an rbtree), sort, the procfs tree (in memory only), `seq_file`, character-device regions (`alloc_chrdev_region`/`cdev_add` onto `register_chrdev`, with Linux's `file_operations` signatures), `kthread_create_on_node` |
| `src/kc/mm.rs` (Rust) | `current` (a stable C view per task), `mm_struct` (in each `Mm`: mm_users = the `Arc`'s strong references, mm_count its weak ones), the mmap lock (`Mm::vm`), `find_vma`, `vm_insert_page`, `handle_mm_fault`, `get_user_pages`/`pin_user_pages`, `unmap_mapping_range`, `struct page` (the `page::Page` array as `rk_vmemmap`), compound pages |

UVM calls into RM through `nvUvmInterface*`: `csrc/nvidia/nv-uvm-interface.c`
compiles NVIDIA's `nv_uvm_interface.c` for that. UVM loads by `late_initcall`, after
nvidia, and only if RM came up; it makes `/dev/nvidia-uvm` and `/dev/nvidia-uvm-tools`.

No Linux config option is defined, so UVM's HMM, ATS/SVA, MMU-notifier, NUMA, P2P-DMA,
CDMM and device-private memory paths are compiled out, as on a Linux kernel built
without them: managed memory works, system-allocated memory (`malloc` pointers on the
GPU) does not.

## Tests

`tests/nvidia.rs` (`uvm_*`), in QEMU, so without a GPU: `user/c/uvmtest.c` does
`UVM_INITIALIZE` and managed memory the way CUDA does (a mapping of the UVM file at
offset = address), faulting it in on the CPU, write-protecting it, splitting it with
`munmap`, and checks nothing leaks over repeated runs.

## Differences from Linux

- The mmap lock is `Mm::vm`, an exclusive mutex: `mmap_read_lock` excludes other
  readers. Correct, but readers serialise; and code that takes it twice in one task
  (Linux allows nested read locks) panics, which shows where.
- A task's C view (`current`) is refreshed by each `rk_current()`: `mm` is NULL in
  kernel threads and once a process has let go of its address space at exit (VMA
  `close` hooks then see `current->mm == NULL`, as on Linux).
- Wait queues, timers and work items allocate their kernel side on first use and are
  never destroyed by UVM (Linux needs no destroy): a small leak for objects that are
  freed, bounded by how many UVM creates (per GPU, per VA space).
- Module parameters keep their defaults (no `/sys/module`), so UVM's built-in tests
  (`uvm_enable_builtin_tests`) are off.
- procfs entries exist in memory but are not visible in `/proc`.
