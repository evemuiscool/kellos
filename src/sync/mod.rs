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
//! - Code that assumes there is a single CPU is marked `// UP-only:` with the reason.
//!
//! # Lock ordering
//!
//! A lock may only be taken while holding locks that come *earlier* in this list.
//! (Locks on the same line are never held together.) Keep this list accurate.
//!
//! Sleeping locks (outermost; never taken under a spinlock):
//! 1. `ext2::DISK` (Mutex<Ext2>)
//! 2. `fs::FileRef` (Mutex<OpenFile>): taken alone, or after `ext2::DISK` is *not* held
//!    (file I/O takes the file, then the filesystem)
//! 3. `ahci::AhciDisk::mem`, `nvme::Controller::st` (Mutex): held across a command,
//!    including the sleep waiting for its completion
//!
//! Spinlocks, process/softirq context only (`SpinLockNoIrq`):
//! 4. `net::NET` (the whole network stack)
//! 5. `usb` per-controller `Xhci`; `pipe` buffers; `fs` RAM inodes (`Node`)
//!
//! IRQ-saving spinlocks (`SpinLock`), in order:
//! 6. `WaitQueue` internal lists (`wake_*` calls into the scheduler while holding one):
//!    `net::NET_WQ`, `tty::TTY_WQ`, pipe `readq`/`writeq`, process `child_wq`, futex waiters,
//!    `workqueue::{WORK_WQ, DONE_WQ}`, `tasklet::KSOFTIRQD_WQ`, `ahci`/`nvme` `COMPLETION_WQ`, ...
//!    Wait conditions run with no queue lock held, so they may take any lock.
//! 7. `process::SCHED` (process table, run state). Never wake a `WaitQueue` under it.
//! 8. `tty` buffers (`SCRIPT`, `INPUT`, `READY`, `LINE`, `TERMIOS`, `CAPTURE`; never two at once
//!    except `TERMIOS` -> others in `set_termios`), `keyboard::{DECODER, RAW, QUEUE}` (the
//!    xHCI event work holds its `Xhci` (5) while feeding `RAW`)
//! 9. `vga::WRITER` -> `fbcon::FB`
//! 10. `serial::SERIAL1` -> `klog::RING`
//! 11. `memory::MEMORY` -> heap `allocator::ALLOCATOR` -> `frame::BUDDY`, `vmm::{VMALLOC, IOREMAP}`
//!     (MEMORY's users allocate; heap growth takes the frame allocator and vmalloc)
//! 12. leaf locks, never nested with each other: `interrupts::{PICS, USED, LINES}`,
//!     `ioapic::LOCK`, `pci::PORT_LOCK`, `ahci::IRQ_HBAS`, `nvme::CONTROLLERS`,
//!     `block::DEVICES`, `usb::{FOUND, CONTROLLERS, ACK_REGS}`, `fs::EXEC_CACHE`, `hw::SKIPPED`,
//!     `workqueue::Q` (queue, item state and flush sequence numbers; wakes happen after
//!     it is dropped), `tasklet::LIST`,
//!     `time::TSC_SOURCE`, `timer::BASE` (the timer heap; callbacks run without it, so a
//!     callback may take any lock a softirq may), `futex::TABLE` (reads the user word while held, which
//!     never faults: the page was checked just before), the internal state locks of `Semaphore`/`RwLock`/`Completion`
//!
//! Softirqs (timer callbacks, tasklets) run with no spinlock held by the code they
//! interrupted (they are deferred while `preempt_count` is non-zero), so they are
//! ordered like process context, minus anything that sleeps. The NET tasklet only
//! `try_lock`s `net::NET`. Work items run in kworker threads with nothing held, like
//! any task, and may sleep.
//!
//! Any lock may be held while calling the heap allocator (`ALLOCATOR` and below are leaves
//! with respect to everything above them), and `serial_println!` may be used under any
//! lock except `SERIAL1`/`RING` themselves.
pub mod mutex;
pub mod percpu;
pub mod spinlock;
pub mod waitqueue;

pub use mutex::{Completion, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, Semaphore};
pub use percpu::{might_sleep, MAX_CPUS};
pub use spinlock::{SpinLock, SpinLockGuard, SpinLockNoIrq, SpinLockNoIrqGuard};
pub use waitqueue::{wait_on, WaitError, WaitOpts, WaitQueue};
