//! kcov: per-task coverage for fuzzers (Linux's kcov ABI, docs/syzkaller.md).
//!
//! A kernel built by tools/build-kcov.sh (`--cfg kellos_kcov`) calls a hook
//! (csrc/lib/kcov.c) from every basic block and comparison. A task that enabled a kcov
//! descriptor gets the program counters, or the operands compared, in a buffer it has
//! mapped: `area[0]` counts the records, which follow it.
//!
//! The device is /sys/kernel/debug/kcov, where Linux's debugfs has it:
//! `KCOV_INIT_TRACE` makes the buffer, mmap maps it, `KCOV_ENABLE` and `KCOV_DISABLE`
//! are per thread. The buffer is always mapped in the kernel, so the hook can't fault. What interrupts and softirqs do is not
//! recorded. `KCOV_REMOTE_ENABLE` (coverage of background threads) is not supported.
use crate::frame::{self, Zone};
use crate::memory;
use crate::mm::{FaultError, FaultPage, Vma, VmOps, VM_DONTEXPAND, VM_IO, VM_PFNMAP};
use crate::pat::CacheType;
use crate::process::{self, Pid};
use crate::sync::percpu::{self, cpu_id, MAX_CPUS};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use crate::vfs::chrdev;
use crate::vfs::file::{File, FileOps};
use crate::vfs::{makedev, tmpfs, InodeRef, Result, S_IFCHR};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use x86_64::PhysAddr;

const PAGE: u64 = 4096;
/// Linux gives debugfs files no device number; ours is a device from the local range.
const KCOV_MAJOR: u32 = 240;

const KCOV_INIT_TRACE: u64 = 0x8008_6301; // _IOR('c', 1, unsigned long)
const KCOV_ENABLE: u64 = 0x6364; // _IO('c', 100)
const KCOV_DISABLE: u64 = 0x6365; // _IO('c', 101)
const KCOV_RESET_TRACE: u64 = 0x6368; // _IO('c', 104)

const KCOV_TRACE_PC: u64 = 0;
const KCOV_TRACE_CMP: u64 = 1;

/// What the hook reads: csrc/lib/kcov.c, `struct kcov_slot`.
#[repr(C, align(64))]
struct Slot {
    /// 0: off, 1: program counters, 2: comparisons.
    mode: AtomicU32,
    area: AtomicU64,
    size: AtomicU64,
    irq_depth: AtomicPtr<AtomicU32>,
    softirq_depth: AtomicPtr<AtomicU32>,
}

const _: () = assert!(crate::gdt::CPU_SELECTOR == 0x38 && MAX_CPUS == 64); // as csrc/lib/kcov.c has them

unsafe extern "C" { static kcov_slots: [Slot; MAX_CPUS]; }

/// Point this CPU's hook at `t` (the task about to run on it), or switch it off.
fn set_slot(t: Option<&Trace>) {
    let s = unsafe { &kcov_slots[cpu_id()] };
    s.mode.store(0, Ordering::Relaxed);
    let Some(t) = t else { return };
    s.area.store(t.virt, Ordering::Relaxed);
    s.size.store(t.size, Ordering::Relaxed);
    s.mode.store(t.mode, Ordering::Relaxed);
}

/// The buffer of one open kcov descriptor. Freed with the last of: the descriptor, its
/// mappings (which hold the file), and the thread tracing into it.
struct Buffer {
    /// Physically contiguous blocks of `BLOCK` pages (the last one may be shorter).
    blocks: Vec<u64>,
    pages: u64,
    /// Its kernel address: in the map of all RAM if there is one block, else a vmap.
    virt: u64,
    /// In u64s, as the user asked for.
    size: u64,
}

/// The largest block the frame allocator has.
const BLOCK: u64 = 1 << frame::MAX_ORDER;

impl Buffer {
    fn new(size: u64) -> Option<Buffer> {
        let pages = (size * 8).div_ceil(PAGE);
        let mut b = Buffer { blocks: Vec::new(), pages, virt: 0, size };
        for at in (0..pages).step_by(BLOCK as usize) {
            let n = (pages - at).min(BLOCK);
            let phys = frame::alloc_contiguous(n, Zone::Any)?.as_u64(); // on failure `b` frees the others
            unsafe { core::ptr::write_bytes((memory::phys_offset() + phys) as *mut u8, 0, (n * PAGE) as usize) };
            b.blocks.push(phys);
        }
        b.virt = if b.blocks.len() == 1 {
            memory::phys_offset() + b.blocks[0]
        } else {
            let frames: Vec<u64> = (0..pages).map(|i| b.page(i)).collect();
            crate::vmm::vmap(&frames, CacheType::WriteBack)?
        };
        Some(b)
    }

    /// The physical address of page `i`.
    fn page(&self, i: u64) -> u64 { self.blocks[(i / BLOCK) as usize] + i % BLOCK * PAGE }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if self.blocks.len() > 1 && self.virt != 0 { crate::vmm::vunmap(self.virt); }
        for (i, &b) in self.blocks.iter().enumerate() {
            frame::free_range(PhysAddr::new(b), (self.pages - i as u64 * BLOCK).min(BLOCK));
        }
    }
}

/// User mappings of a buffer of several blocks: filled in on first touch.
impl VmOps for Buffer {
    fn fault(&self, vma: &Vma, addr: u64, _write: bool) -> core::result::Result<FaultPage, FaultError> {
        let i = vma.pgoff + (addr - vma.start) / PAGE;
        if i >= self.pages { return Err(FaultError::Bus(crate::mm::BUS_ADRERR)); }
        Ok(FaultPage::Pfn(self.page(i) / PAGE))
    }
}

/// A thread's tracing state (`Process::kcov`).
pub struct Trace { virt: u64, size: u64, mode: u32, kcov: Arc<Kcov> }

/// The state of one open descriptor.
struct Kcov(SpinLockNoIrq<State>);

#[derive(Default)]
struct State { buf: Option<Arc<Buffer>>, owner: Option<Pid> }

/// The file operations of an open descriptor.
struct KcovFile(Arc<Kcov>);

impl KcovFile {
    fn init_trace(&self, size: u64) -> Result<()> {
        if size < 2 || size > i32::MAX as u64 / 8 { return Err(EINVAL); }
        if self.0.0.lock().buf.is_some() { return Err(EBUSY); }
        let buf = Arc::new(Buffer::new(size).ok_or(ENOMEM)?);
        let mut s = self.0.0.lock();
        if s.buf.is_some() { drop(s); return Err(EBUSY); }
        s.buf = Some(buf);
        Ok(())
    }

    fn enable(&self, mode: u64) -> Result<()> {
        let mode = match mode { KCOV_TRACE_PC => 1, KCOV_TRACE_CMP => 2, _ => return Err(EINVAL) };
        if process::with_current(|p| p.kcov.is_some()) { return Err(EBUSY); }
        let (virt, size) = {
            let mut s = self.0.0.lock();
            let Some(b) = &s.buf else { return Err(EINVAL) };
            let at = (b.virt, b.size);
            if s.owner.is_some() { return Err(EBUSY); }
            s.owner = Some(process::current_pid());
            at
        };
        let t = Arc::new(Trace { virt, size, mode, kcov: self.0.clone() });
        process::with_current(|p| p.kcov = Some(t.clone()));
        set_slot(Some(&t));
        Ok(())
    }

    /// Is the current thread tracing into this descriptor?
    fn mine(&self) -> bool {
        process::with_current(|p| p.kcov.as_ref().is_some_and(|t| Arc::ptr_eq(&t.kcov, &self.0)))
    }
}

impl FileOps for KcovFile {
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> {
        match cmd {
            KCOV_INIT_TRACE => self.init_trace(arg)?,
            KCOV_ENABLE => self.enable(arg)?,
            KCOV_DISABLE => {
                if arg != 0 || !self.mine() { return Err(EINVAL); }
                stop_current();
            }
            KCOV_RESET_TRACE => {
                if arg != 0 || !self.mine() { return Err(EINVAL); }
                let s = self.0.0.lock();
                if let Some(b) = &s.buf {
                    unsafe { &*(b.virt as *const AtomicU64) }.store(0, Ordering::Relaxed);
                }
            }
            _ => return Err(ENOTTY),
        }
        Ok(0)
    }

    fn mmap(&self, _f: &File, vma: &mut Vma) -> Result<()> {
        let s = self.0.0.lock();
        let Some(b) = &s.buf else { return Err(EINVAL) };
        if vma.pgoff != 0 || vma.len() != b.pages * PAGE { return Err(EINVAL); }
        if let [phys] = b.blocks[..] { return crate::mm::remap_pfn_range(vma, phys, b.pages * PAGE, CacheType::WriteBack); }
        vma.ops = Some(b.clone());
        vma.mapping = None;
        vma.flags |= VM_PFNMAP | VM_IO | VM_DONTEXPAND;
        Ok(())
    }

    fn seekable(&self) -> bool { false }
}

/// Stop tracing the current thread (KCOV_DISABLE, exit).
pub fn stop_current() {
    set_slot(None);
    let Some(t) = process::with_current(|p| p.kcov.take()) else { return };
    t.kcov.0.lock().owner = None;
    // The last reference may free the buffer: outside the scheduler lock.
    drop(t);
}

/// `schedule` is switching this CPU to a task with tracing state `t`.
pub fn switch_to(t: Option<&Trace>) { set_slot(t); }

/// Set up the per-CPU slots and register the device. `debug` is /sys/kernel/debug.
pub fn init(debug: &InodeRef) {
    for i in 0..MAX_CPUS {
        let (s, c) = (unsafe { &kcov_slots[i] }, percpu::cpu(i));
        s.irq_depth.store(&c.irq_depth as *const _ as *mut _, Ordering::Relaxed);
        s.softirq_depth.store(&c.softirq_depth as *const _ as *mut _, Ordering::Relaxed);
    }
    chrdev::register(KCOV_MAJOR, "kcov", |_| Ok(Arc::new(KcovFile(Arc::new(Kcov(SpinLockNoIrq::new(State::default()))))))).expect("kcov major");
    tmpfs::add_node(debug, "kcov", S_IFCHR | 0o600, makedev(KCOV_MAJOR, 0));
}
