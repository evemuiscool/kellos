//! Locking and sleeping primitives, and the per-CPU context they check.
//!
//! | primitive        | may sleep? | usable from IRQ? | notes                                  |
//! |------------------|------------|------------------|----------------------------------------|
//! | `SpinLock<T>`    | no         | yes              | interrupts off while held (irqsave)    |
//! | `SpinLockNoIrq<T>`| no        | no (softirq ok)  | interrupts left as they are            |
//! | `Mutex<T>`       | holder may | no               | sleeping lock                          |
//! | `RwLock<T>`      | holder may | no               | sleeping, writer-preferring            |
//! | `Semaphore`      | `down` may | `up` yes         |                                        |
//! | `Completion`     | `wait` may | `complete` yes   |                                        |
//! | `WaitQueue`      | waits may  | wakes yes        | the primitive everything sleeps on     |
//!
//! Rules:
//! - Every shared structure is protected by a real lock. "Interrupts are off, so we are
//!   alone" is never an excuse: another CPU doesn't care about our IF flag.
//! - Data an interrupt handler touches uses `SpinLock`. Data only touched in process or
//!   softirq context and never held across a sleep uses `SpinLockNoIrq`. Data held across
//!   anything that can sleep (disk I/O, waiting for a device) uses `Mutex`.
//! - Spinlocks raise the per-CPU preempt count; `might_sleep()` (called by every sleeping
//!   primitive) panics if a sleep is attempted while it is non-zero, in a hard IRQ, or in a
//!   softirq. Taking a spinlock this CPU already holds panics rather than hanging.
//! - Several CPUs run kernel code at once (smp.rs). The kernel is not preemptible, so a
//!   task only changes CPU when it sleeps, and the per-CPU counts below are always zero
//!   at that point. Device interrupts all go to CPU 0; timer interrupts and IPIs come to
//!   every CPU.
//! - Every spin loop calls `tlb::poll()` (spinlocks do it for you): a CPU waiting with
//!   interrupts off must still answer TLB shootdowns, or two CPUs can wait for each
//!   other forever.
//!
//! # Lock ordering
//!
//! A lock may only be taken while holding locks that come *earlier* in this list.
//! (Locks on the same line are never held together.) Keep this list accurate.
//!
//! Sleeping locks (outermost; never taken under a spinlock), in order:
//! 1. `vfs::mount::NAMESPACE` (mount/umount: changes to the mount tree)
//! 2. `SuperBlock::rename_lock` (cross-directory rename and RENAME_EXCHANGE, per fs)
//! 3. `File::pos` (an open file's offset: held across one read/write/lseek/getdents)
//! 4. `Inode::lock` (directory operations on that directory: parent before child,
//!    and for rename the two parents in address order; a regular file's writes and
//!    truncate, which makes O_APPEND atomic)
//! 4a. `mm::Mm::vm` (the mmap lock: one address space's VMAs and page tables; page
//!    faults take it, so no user memory is touched while holding it. Other processes'
//!    `vm` are taken under `AddressSpace` truncation and writeback: `try_lock` only
//!    when harvesting dirty bits and swapping out, so the swapper may hold another
//!    process's `vm` across the swap write)
//! 5. `AddressSpace::wb_lock` (one writeback of a mapping at a time)
//! 6. page locks (`PG_LOCKED` in `page::Page`, sleeping on `page::PAGE_WQ`): file
//!    pages, held while a page is read in, written to, written back or truncated.
//!    Two page locks are taken only in ascending index order, on one mapping.
//! 7. `ext2::E2Node::io` (one file's block map; held across data I/O and freeing)
//! 8. `ext2::Ext2Fs::st` (allocation: superblock, group descriptors, bitmaps)
//! 9. buffer-cache page locks (`vfs::bdev`, the block device's mapping: held only
//!    inside `Bdev::modify`/reads of one block, never two at once)
//! 10. `ahci::AhciDisk::mem`, `nvme::Controller::st` (Mutex): held across a command,
//!    including the sleep waiting for its completion
//!    `virtio::disk::Disk::rmw` -> `virtio::{blk, scsi}` `st`; `virtio::{rng::RNG, gpu::GPU}`
//! 10a. `logdisk::STATE` (Mutex: across the log write) -> `usb` per-controller `Xhci`
//!    (Mutex: across a transfer, sleeping on `usb::EVENT_WQ` for its completion)
//!
//! Spinlocks, process/softirq context only (`SpinLockNoIrq`), in order:
//! 11. `net::NET` (the whole network stack; `NetNs::stack` for another network namespace's:
//!     never two at once)
//! 12. `vfs::pagecache::LRU` (global page LRU) -> `AddressSpace::pages` (page tree)
//!     -> `AddressSpace::dirty`; `pagecache::DIRTY_MAPPINGS`
//! 13. `vfs::dentry::LRU`, `Dentry::inner`: one at a time (never nested, also not one
//!     dentry's `inner` inside another's). Dentries and inodes are never *dropped*
//!     under them: victims are collected and dropped after unlocking (dropping can
//!     do I/O).
//! 14. leaf VFS spinlocks, never nested with each other or held across I/O:
//!     `SuperBlock::icache`, `Inode::meta`, `Inode::private`, `File::private`,
//!     `ext2::E2Node::{raw, ext_cache}`, tmpfs directory maps, `vfs::mount::{MOUNTS, TYPES,
//!     DEFERRED}`, `chrdev::DRIVERS`, `bdev::BDEVS`, `devfs::{ROOT, BLOCK_NODES}`,
//!     `ext2::{DISK, KEEP}`, `pipe` buffers
//!
//! 14a. `virtio::console::{CONSOLES, TTYS}` -> its `PortState` -> `pty::Pty::st`;
//!     `virtio::input::DEVS` (held while events are passed on)
//!
//! IRQ-saving spinlocks (`SpinLock`), in order:
//! 15. `WaitQueue` internal lists (`wake_*` calls into the scheduler while holding one):
//!    `net::NET_WQ`, `tty::TTY_WQ`, pipe `readq`/`writeq`, process `child_wq`, futex waiters,
//!    `workqueue::{WORK_WQ, DONE_WQ}`, `tasklet::KSOFTIRQD_WQ`, `ahci`/`nvme` `COMPLETION_WQ`, ...
//!    Wait conditions run with no queue lock held, so they may take any lock.
//! 16. `process::SCHED` (process table, run queue shared by all CPUs, run state). Never
//!     wake a `WaitQueue` under it. Queuing a task sends a reschedule IPI under it (an
//!     ICR write, no lock).
//!     -> the state threads share, leaves taken under it or alone, never two at once:
//!     `signal::SigGroup` (`Process::sig.group`), `process::FdTable` (`Process::fds`),
//!     `process::FsRef` (`Process::fs`). No file or dentry is dropped under them.
//! 17. `tty` buffers (`SCRIPT`, `INPUT`, `READY`, `LINE`, `TERMIOS`, `CAPTURE`; never two at once
//!    except `TERMIOS` -> others in `set_termios`), `keyboard::{DECODER, RAW, QUEUE}` (the
//!    xHCI event work holds its `Xhci` (10a) while feeding `RAW`)
//! 18. `vga::WRITER` -> `fbcon::FB`
//! 19. `serial::SERIAL1` -> `klog::RING`
//! 20. `memory::MEMORY` -> `mm::swap::AREAS` (slot counts: zap and fork free and copy
//!     swap entries under MEMORY; nothing is allocated or freed under AREAS)
//!     -> heap `allocator::ALLOCATOR` -> `frame::BUDDY`, `vmm::{VMALLOC, IOREMAP}`
//!     (MEMORY's users allocate; heap growth takes the frame allocator and vmalloc)
//! 21. leaf locks, never nested with each other: `interrupts::{PICS, USED, LINES}`,
//!     `tlb::LOCK` (one shootdown in flight; taken under any lock, interrupts off),
//!     `ioapic::LOCK`, `pci::PORT_LOCK`, `ahci::IRQ_HBAS`, `virtio::pci::INTX`, `nvme::CONTROLLERS`,
//!     `block::DEVICES`, `usb::{FOUND, CONTROLLERS, ACK_REGS}`, `hw::SKIPPED`,
//!     `workqueue::Q` (queue, item state and flush sequence numbers; wakes happen after
//!     it is dropped), `tasklet::LIST`,
//!     `time::TSC_SOURCE`, `timer::BASE` (the timer heap; callbacks run without it, so a
//!     callback may take any lock a softirq may), `futex::TABLE` (reads the user word while held, which
//!     never faults: the page was checked just before), the internal state locks of `Semaphore`/`RwLock`/`Completion`,
//!     `random::STATE`, `kc::pci::{ACTIONS[v], INTX_USERS}` (C IRQ handlers are called after `ACTIONS` is dropped)
//!
//! C code (csrc/, src/kc): `kc::pci::DEVICES` is a sleeping lock taken first, before
//! anything above (it is held across C `probe`/`remove`, which may take anything). Each
//! C `pci_dev`'s `irqs` Mutex comes after it. C's own locks (`spinlock_t`, `struct mutex`
//! etc.) are ordered by the C code using them; a `spinlock_t` is the same lock word as
//! `SpinLock`, so the same context rules and checks apply.
//!
//! Softirqs (timer callbacks, tasklets) run with no spinlock held by the code they
//! interrupted (they are deferred while `preempt_count` is non-zero), so they are
//! ordered like process context, minus anything that sleeps. The NET tasklet only
//! `try_lock`s the stacks, unless a veth pair has packets waiting. Work items run in kworker threads with nothing held, like
//! any task, and may sleep.
//!
//! Process-table rule: `SCHED` (16) is held by `with_current`/`with_sched`, so nothing
//! that holds a dentry, inode, file, mount or network namespace reference may *drop the last one* inside
//! those closures (exit, execve, dup2 and close take them out and drop them after).
//!
//! Any lock may be held while calling the heap allocator (`ALLOCATOR` and below are leaves
//! with respect to everything above them), and `serial_println!` may be used under any
//! lock except `SERIAL1`/`RING` themselves.
/// Body of a busy-wait loop: a pause, and an answer to any pending TLB shootdown (a CPU
/// spinning with interrupts off would otherwise block it forever). Use it in every
/// spin loop instead of `core::hint::spin_loop()`.
#[inline]
pub fn cpu_relax() {
    core::hint::spin_loop();
    crate::tlb::poll();
    #[cfg(kellos_kcov)]
    crate::lockup::check();
}

pub mod mutex;
pub mod percpu;
pub mod spinlock;
pub mod waitqueue;

pub use mutex::{Completion, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, Semaphore};
pub use percpu::{might_sleep, MAX_CPUS};
pub use spinlock::{SpinLock, SpinLockGuard, SpinLockNoIrq, SpinLockNoIrqGuard};
pub use waitqueue::{wait_on, WaitError, WaitOpts, WaitQueue};
