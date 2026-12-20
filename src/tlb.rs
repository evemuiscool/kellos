//! TLB shootdowns: making other CPUs forget translations this one changed.
//!
//! Changing or removing a page table entry only flushes the local TLB (`invlpg`). Any
//! other CPU that may have cached the old translation must flush it too *before* the
//! page (or the page table) is reused, so every flush here is synchronous: it returns
//! once every target CPU has done it.
//!
//! - Kernel mappings (vmalloc, ioremap, the physical map's attributes) are shared by all
//!   address spaces, so every online CPU is a target.
//! - A user address space is only targeted on the CPUs that have it loaded right now
//!   (`PerCpu::cr3`, updated on every CR3 write). A CPU that switches to it later loads
//!   CR3 after the PTE changed, and a CR3 write flushes every non-global entry.
//!
//! One request is in flight at a time (`LOCK`). The initiator publishes it, sets a bit
//! per target in `PENDING`, sends `TLB_VECTOR` IPIs and spins until the bits are clear.
//! It may be holding spinlocks with interrupts off, and so may a target that is
//! spinning for one of them; so every spin loop in the kernel (spinlocks, this one,
//! `del_timer_sync`) calls `poll`, which answers a pending request. That rules out the
//! deadlock where two CPUs wait for each other with interrupts off.
use crate::sync::percpu::{self, cpu, cpu_id};
use core::sync::atomic::{fence, AtomicBool, AtomicU64, Ordering};
use x86_64::instructions::interrupts;
use x86_64::registers::control::{Cr3, Cr4, Cr4Flags};
use x86_64::structures::paging::PhysFrame;
use x86_64::VirtAddr;

/// `cr3` value meaning "kernel mapping: every CPU".
const KERNEL: u64 = 0;
/// Page counts above this flush everything instead.
const FULL_FLUSH_PAGES: u64 = 32;
/// `pages` value meaning "everything".
const ALL: u64 = u64::MAX;

static LOCK: AtomicBool = AtomicBool::new(false);
static REQ_CR3: AtomicU64 = AtomicU64::new(0);
static REQ_START: AtomicU64 = AtomicU64::new(0);
static REQ_PAGES: AtomicU64 = AtomicU64::new(0);
/// CPUs that still have to carry out the current request.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// Shootdowns sent / requests carried out for other CPUs (stats, tests).
pub static SENT: AtomicU64 = AtomicU64::new(0);
pub static HANDLED: AtomicU64 = AtomicU64::new(0);

/// Flush everything on this CPU, global entries included.
pub fn flush_all_local() {
    let cr4 = Cr4::read();
    if cr4.contains(Cr4Flags::PAGE_GLOBAL) {
        unsafe { Cr4::write(cr4 - Cr4Flags::PAGE_GLOBAL); Cr4::write(cr4); }
    } else {
        x86_64::instructions::tlb::flush_all();
    }
}

fn flush_local(cr3: u64, start: u64, pages: u64) {
    if cr3 != KERNEL && Cr3::read().0.start_address().as_u64() != cr3 { return; }
    if pages > FULL_FLUSH_PAGES {
        if cr3 == KERNEL { flush_all_local() } else { x86_64::instructions::tlb::flush_all() }
    } else {
        for i in 0..pages { x86_64::instructions::tlb::flush(VirtAddr::new(start + i * 4096)); }
    }
}

/// Load `l4` into CR3 on this CPU, recording it for shootdowns.
pub fn load_cr3(l4: PhysFrame) {
    let c = percpu::this_cpu();
    // Recorded first: an initiator that misses the new value (it reads it after
    // changing the PTEs) is one whose change this CR3 load will already see.
    c.cr3.store(l4.start_address().as_u64(), Ordering::SeqCst);
    let (cur, flags) = Cr3::read();
    if cur != l4 { unsafe { Cr3::write(l4, flags) }; }
}

/// Record the CR3 this CPU already has loaded (boot, AP startup).
pub fn note_cr3() {
    percpu::this_cpu().cr3.store(Cr3::read().0.start_address().as_u64(), Ordering::SeqCst);
}

/// Flush `pages` kernel pages from `start` on every CPU.
pub fn flush_kernel(start: u64, pages: u64) { shootdown(KERNEL, start, pages) }

/// Flush every kernel translation (and paging-structure caches) on every CPU.
pub fn flush_kernel_all() { shootdown(KERNEL, 0, ALL) }

/// Flush all of address space `l4` (and its paging-structure caches) wherever it is loaded.
pub fn flush_user_all(l4: PhysFrame) { shootdown(l4.start_address().as_u64(), 0, ALL) }

/// Flush `pages` pages from `start` of address space `l4` wherever it is loaded.
pub fn flush_user(l4: PhysFrame, start: u64, pages: u64) { shootdown(l4.start_address().as_u64(), start, pages) }

fn shootdown(cr3: u64, start: u64, pages: u64) {
    flush_local(cr3, start, pages);
    let me = cpu_id();
    let online = percpu::online_mask() & !(1 << me);
    if online == 0 { return; }
    fence(Ordering::SeqCst); // the PTE writes before the reads of other CPUs' CR3
    let mut targets = 0u64;
    for i in 0..percpu::MAX_CPUS {
        if online & (1 << i) == 0 { continue; }
        let c = cpu(i).cr3.load(Ordering::SeqCst);
        if cr3 == KERNEL || c == cr3 || c == 0 { targets |= 1 << i; }
    }
    if targets == 0 { return; }
    let was_on = interrupts::are_enabled();
    interrupts::disable();
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        #[cfg(kellos_kcov)]
        crate::lockup::wait_for(None); // the holder waits for someone itself
        crate::sync::cpu_relax();
    }
    REQ_CR3.store(cr3, Ordering::Relaxed);
    REQ_START.store(start, Ordering::Relaxed);
    REQ_PAGES.store(pages, Ordering::Relaxed);
    PENDING.store(targets, Ordering::Release);
    SENT.fetch_add(1, Ordering::Relaxed);
    for i in 0..percpu::MAX_CPUS {
        if targets & (1 << i) != 0 {
            crate::lapic::send_ipi(cpu(i).apic_id.load(Ordering::Relaxed), crate::smp::TLB_VECTOR);
        }
    }
    let warn = crate::time::tsc_deadline_ms(2000);
    let mut warned = false;
    while PENDING.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
        #[cfg(kellos_kcov)]
        {
            crate::lockup::wait_for(match PENDING.load(Ordering::Relaxed) { 0 => None, p => Some(p.trailing_zeros() as usize) });
            crate::lockup::check();
        }
        if !warned && crate::time::tsc_passed(warn) {
            warned = true;
            crate::serial_println!("[tlb] cpu {}: shootdown still waiting for cpus {:#x}", me, PENDING.load(Ordering::Relaxed));
        }
    }
    #[cfg(kellos_kcov)]
    crate::lockup::wait_done();
    LOCK.store(false, Ordering::Release);
    if was_on { interrupts::enable(); }
}

/// Carry out the pending request for this CPU, if any. Called by the IPI handler and
/// from every spin loop.
#[inline]
pub fn poll() {
    let bit = 1u64 << cpu_id();
    if PENDING.load(Ordering::Relaxed) & bit == 0 { return; }
    handle(bit);
}

#[cold]
fn handle(bit: u64) {
    if PENDING.load(Ordering::Acquire) & bit == 0 { return; }
    let (cr3, start, pages) = (REQ_CR3.load(Ordering::Relaxed), REQ_START.load(Ordering::Relaxed), REQ_PAGES.load(Ordering::Relaxed));
    flush_local(cr3, start, pages);
    HANDLED.fetch_add(1, Ordering::Relaxed);
    PENDING.fetch_and(!bit, Ordering::Release);
}

/// The `TLB_VECTOR` IPI.
pub fn ipi() -> u8 {
    poll();
    crate::interrupts::IRQ_NONE
}
