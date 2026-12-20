//! Spinlocks.
//!
//! - `SpinLock<T>`: disables interrupts on this CPU while held and restores the previous
//!   interrupt state on drop (spin_lock_irqsave). Use it for anything an interrupt
//!   handler can touch.
//! - `SpinLockNoIrq<T>`: leaves interrupts alone (spin_lock). Only for data never touched
//!   from hard-IRQ context. Softirqs don't run while any spinlock is held (they only run
//!   from interrupt exit with a zero preempt count), so softirq-shared data may use it.
//!
//! Both raise the per-CPU preempt count while held, which makes `might_sleep` catch a
//! sleep under a spinlock and keeps softirqs from running on top of the holder. Taking a
//! lock this CPU already holds panics instead of hanging (it could never be released).
use super::percpu::{self, cpu_id};
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicUsize, Ordering};
use x86_64::instructions::interrupts;

/// The raw lock word: 0 = free, else holder's cpu id + 1. (C's `spinlock_t` is one.)
#[repr(transparent)]
struct Raw { owner: AtomicUsize }

impl Raw {
    const fn new() -> Raw { Raw { owner: AtomicUsize::new(0) } }

    #[track_caller]
    fn acquire(&self, name: &'static str) {
        let me = cpu_id() + 1;
        loop {
            match self.owner.compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => return,
                Err(o) if o == me => {
                    // Release so the panic handler can print through the same lock.
                    self.owner.store(0, Ordering::Release);
                    panic!("{} taken recursively on cpu {} at {}", name, me - 1, core::panic::Location::caller());
                }
                // Answer TLB shootdowns while waiting: the holder may be waiting for us (tlb.rs).
                Err(_) => {
                    #[cfg(kellos_kcov)]
                    crate::lockup::wait_for(self.owner.load(Ordering::Relaxed).checked_sub(1));
                    while self.owner.load(Ordering::Relaxed) != 0 { crate::sync::cpu_relax(); }
                    #[cfg(kellos_kcov)]
                    crate::lockup::wait_done();
                }
            }
        }
    }
    fn try_acquire(&self) -> bool {
        self.owner.compare_exchange(0, cpu_id() + 1, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }
    fn release(&self) { self.owner.store(0, Ordering::Release); }
    fn is_locked(&self) -> bool { self.owner.load(Ordering::Relaxed) != 0 }
    fn held_here(&self) -> bool { self.owner.load(Ordering::Relaxed) == cpu_id() + 1 }
}

/// C's `spin_lock`/`spin_lock_irqsave` (src/kc/sync.rs): the same protocol as
/// `SpinLock::lock` on a bare lock word. Returns whether interrupts were on.
///
/// # Safety
/// `word` must point to a live, 8-byte aligned `spinlock_t`.
#[track_caller]
pub(crate) unsafe fn c_lock(word: *const usize, irqsave: bool) -> bool {
    let raw = unsafe { &*(word as *const Raw) };
    let irq_was_on = irqsave && interrupts::are_enabled();
    if irq_was_on { interrupts::disable(); }
    percpu::preempt_disable();
    raw.acquire("C spinlock_t");
    irq_was_on
}

/// C's `spin_trylock` (interrupts left alone).
///
/// # Safety
/// As `c_lock`.
pub(crate) unsafe fn c_trylock(word: *const usize) -> bool {
    let raw = unsafe { &*(word as *const Raw) };
    percpu::preempt_disable();
    if raw.try_acquire() { return true; }
    percpu::preempt_enable();
    false
}

/// C's `spin_unlock`/`spin_unlock_irqrestore`.
///
/// # Safety
/// As `c_lock`, and this CPU must hold the lock.
pub(crate) unsafe fn c_unlock(word: *const usize, irq_restore: bool) {
    let raw = unsafe { &*(word as *const Raw) };
    let me = cpu_id() + 1;
    let owner = raw.owner.load(Ordering::Relaxed);
    if owner != me {
        panic!("C spin_unlock of {:p} on cpu {}: held by {}", word, me - 1,
            if owner == 0 { alloc::string::String::from("nobody") } else { alloc::format!("cpu {}", owner - 1) });
    }
    raw.release();
    percpu::preempt_enable();
    if irq_restore { interrupts::enable(); }
    softirq_catch_up();
}

/// Softirqs don't run on interrupt exit while a spinlock is held, and an interrupt
/// that found one held leaves its softirq pending. Code that keeps taking spinlocks
/// (reclaim under memory pressure) could then hold CPU 0's timers off for seconds, so
/// releasing the last lock with interrupts on runs what is pending: the same point an
/// interrupt could have arrived at and run them.
#[inline]
fn softirq_catch_up() {
    if percpu::softirq_pending_fast() && percpu::preempt_count() == 0 && interrupts::are_enabled() {
        crate::softirq::run_pending(true);
    }
}

macro_rules! spinlock {
    ($Lock:ident, $Guard:ident, $irq:expr, $doc:literal) => {
        #[doc = $doc]
        pub struct $Lock<T: ?Sized> { raw: Raw, data: UnsafeCell<T> }
        unsafe impl<T: ?Sized + Send> Sync for $Lock<T> {}
        unsafe impl<T: ?Sized + Send> Send for $Lock<T> {}

        pub struct $Guard<'a, T: ?Sized> { lock: &'a $Lock<T>, irq_was_on: bool, _not_send: core::marker::PhantomData<*const ()> }

        impl<T> $Lock<T> {
            pub const fn new(v: T) -> Self { $Lock { raw: Raw::new(), data: UnsafeCell::new(v) } }
            pub fn into_inner(self) -> T { self.data.into_inner() }
        }

        impl<T: ?Sized> $Lock<T> {
            #[track_caller]
            #[inline]
            pub fn lock(&self) -> $Guard<'_, T> {
                let irq_was_on = if $irq { let on = interrupts::are_enabled(); if on { interrupts::disable(); } on } else { false };
                percpu::preempt_disable();
                self.raw.acquire(core::any::type_name::<Self>());
                $Guard { lock: self, irq_was_on, _not_send: core::marker::PhantomData }
            }
            pub fn try_lock(&self) -> Option<$Guard<'_, T>> {
                let irq_was_on = if $irq { let on = interrupts::are_enabled(); if on { interrupts::disable(); } on } else { false };
                percpu::preempt_disable();
                if self.raw.try_acquire() {
                    Some($Guard { lock: self, irq_was_on, _not_send: core::marker::PhantomData })
                } else {
                    percpu::preempt_enable();
                    if irq_was_on { interrupts::enable(); }
                    None
                }
            }
            pub fn is_locked(&self) -> bool { self.raw.is_locked() }
            /// Held by this CPU (taking it again would wait for ourselves).
            pub fn held_here(&self) -> bool { self.raw.held_here() }
            /// Break the lock (panic paths only).
            pub unsafe fn force_unlock(&self) { self.raw.release(); }
            pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }
        }

        impl<T: ?Sized> Deref for $Guard<'_, T> {
            type Target = T;
            fn deref(&self) -> &T { unsafe { &*self.lock.data.get() } }
        }
        impl<T: ?Sized> DerefMut for $Guard<'_, T> {
            fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.lock.data.get() } }
        }
        impl<T: ?Sized> Drop for $Guard<'_, T> {
            #[inline]
            fn drop(&mut self) {
                self.lock.raw.release();
                percpu::preempt_enable();
                if self.irq_was_on { interrupts::enable(); }
                softirq_catch_up();
            }
        }
        impl<T: Default> Default for $Lock<T> { fn default() -> Self { Self::new(T::default()) } }
    };
}

spinlock!(SpinLock, SpinLockGuard, true, "IRQ-saving spinlock: interrupts are off while it is held.");
spinlock!(SpinLockNoIrq, SpinLockNoIrqGuard, false, "Spinlock that leaves interrupts alone: never take it in hard-IRQ context.");
