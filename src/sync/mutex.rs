//! Sleeping locks: `Mutex<T>`, `RwLock<T>`, `Semaphore`, and `Completion`.
//!
//! All of them block by sleeping on a `WaitQueue`, so they may only be used where
//! sleeping is allowed (`might_sleep`): never in interrupt or softirq context and never
//! under a spinlock. In exchange they may be held across anything that sleeps (disk I/O,
//! waiting for a device, allocating with a sleeping allocator later on).
use super::percpu::might_sleep;
use super::spinlock::SpinLock;
use super::waitqueue::{WaitError, WaitQueue};
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// ---------------- Mutex ----------------

pub struct Mutex<T: ?Sized> {
    locked: AtomicBool,
    /// Pid holding it (diagnostics: re-locking by the holder panics).
    owner: AtomicU64,
    wq: WaitQueue,
    data: UnsafeCell<T>,
}
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}

pub struct MutexGuard<'a, T: ?Sized> { m: &'a Mutex<T>, _not_send: core::marker::PhantomData<*const ()> }

const NO_OWNER: u64 = u64::MAX;

impl<T> Mutex<T> {
    pub const fn new(v: T) -> Self {
        Mutex { locked: AtomicBool::new(false), owner: AtomicU64::new(NO_OWNER), wq: WaitQueue::new(), data: UnsafeCell::new(v) }
    }
}

impl<T: ?Sized> Mutex<T> {
    fn try_acquire(&self) -> bool {
        self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok()
    }

    #[track_caller]
    pub fn lock(&self) -> MutexGuard<'_, T> {
        might_sleep();
        if !self.try_acquire() {
            let me = crate::process::current_pid();
            if crate::process::sched_running() && self.owner.load(Ordering::Relaxed) == me {
                panic!("Mutex<{}> locked twice by pid {} at {}", core::any::type_name::<T>(), me, core::panic::Location::caller());
            }
            self.wq.wait_event(|| self.try_acquire());
        }
        self.owner.store(crate::process::current_pid(), Ordering::Relaxed);
        MutexGuard { m: self, _not_send: core::marker::PhantomData }
    }

    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        if !self.try_acquire() { return None; }
        self.owner.store(crate::process::current_pid(), Ordering::Relaxed);
        Some(MutexGuard { m: self, _not_send: core::marker::PhantomData })
    }

    pub fn is_locked(&self) -> bool { self.locked.load(Ordering::Relaxed) }
    /// (locked, holder pid, waiters queued; None if the queue lock is busy). Debug dumps.
    pub fn debug_state(&self) -> (bool, u64, Option<usize>) {
        (self.is_locked(), self.owner.load(Ordering::Relaxed), self.wq.try_len())
    }
    pub fn get_mut(&mut self) -> &mut T { self.data.get_mut() }

    /// Lock without a guard (C's lock/unlock pairs): `unlock_raw` releases it.
    #[track_caller]
    pub fn lock_raw(&self) { core::mem::forget(self.lock()); }
    pub fn try_lock_raw(&self) -> bool { self.try_lock().map(core::mem::forget).is_some() }
    /// Release a lock taken with `lock_raw`/`try_lock_raw`.
    ///
    /// # Safety
    /// The caller holds it, and no guard of it exists.
    pub unsafe fn unlock_raw(&self) { drop(MutexGuard { m: self, _not_send: core::marker::PhantomData }); }
    /// The data, for a caller that holds the lock some other way (`lock_raw`, or a
    /// guard further up its stack).
    ///
    /// # Safety
    /// The lock is held by the caller's task, and no other reference to the data is
    /// in use meanwhile.
    pub unsafe fn data_locked(&self) -> &mut T { unsafe { &mut *self.data.get() } }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.m.data.get() } }
}
impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.m.data.get() } }
}
impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        self.m.owner.store(NO_OWNER, Ordering::Relaxed);
        self.m.locked.store(false, Ordering::Release);
        self.m.wq.wake_one();
    }
}

// ---------------- Semaphore ----------------

pub struct Semaphore { count: SpinLock<usize>, wq: WaitQueue }

impl Semaphore {
    pub const fn new(n: usize) -> Semaphore { Semaphore { count: SpinLock::new(n), wq: WaitQueue::new() } }

    fn try_down_raw(&self) -> bool {
        let mut c = self.count.lock();
        if *c > 0 { *c -= 1; true } else { false }
    }

    pub fn try_down(&self) -> bool { self.try_down_raw() }

    #[track_caller]
    pub fn down(&self) { might_sleep(); self.wq.wait_event(|| self.try_down_raw()); }

    #[track_caller]
    pub fn down_interruptible(&self) -> Result<(), WaitError> {
        might_sleep();
        self.wq.wait_event_interruptible(|| self.try_down_raw())
    }

    #[track_caller]
    pub fn down_timeout(&self, ns: u64) -> bool { might_sleep(); self.wq.wait_event_timeout(|| self.try_down_raw(), ns) }

    /// Release one unit (any context).
    pub fn up(&self) {
        *self.count.lock() += 1;
        self.wq.wake_one();
    }

    pub fn count(&self) -> usize { *self.count.lock() }
}

// ---------------- RwLock ----------------

struct RwState { readers: usize, writer: bool, writers_waiting: usize }

/// Sleeping reader/writer lock. Writers have priority: once one waits, new readers queue.
pub struct RwLock<T: ?Sized> { st: SpinLock<RwState>, wq: WaitQueue, data: UnsafeCell<T> }
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLock<T> {}
unsafe impl<T: ?Sized + Send> Send for RwLock<T> {}

pub struct RwLockReadGuard<'a, T: ?Sized> { l: &'a RwLock<T>, _not_send: core::marker::PhantomData<*const ()> }
pub struct RwLockWriteGuard<'a, T: ?Sized> { l: &'a RwLock<T>, _not_send: core::marker::PhantomData<*const ()> }

impl<T> RwLock<T> {
    pub const fn new(v: T) -> Self {
        RwLock { st: SpinLock::new(RwState { readers: 0, writer: false, writers_waiting: 0 }), wq: WaitQueue::new(), data: UnsafeCell::new(v) }
    }
}

impl<T: ?Sized> RwLock<T> {
    #[track_caller]
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        might_sleep();
        self.wq.wait_event(|| {
            let mut s = self.st.lock();
            if s.writer || s.writers_waiting > 0 { return false; }
            s.readers += 1;
            true
        });
        RwLockReadGuard { l: self, _not_send: core::marker::PhantomData }
    }

    #[track_caller]
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        might_sleep();
        self.st.lock().writers_waiting += 1;
        self.wq.wait_event(|| {
            let mut s = self.st.lock();
            if s.writer || s.readers > 0 { return false; }
            s.writer = true;
            s.writers_waiting -= 1;
            true
        });
        RwLockWriteGuard { l: self, _not_send: core::marker::PhantomData }
    }

    pub fn readers(&self) -> usize { self.st.lock().readers }
}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.l.data.get() } }
}
impl<T: ?Sized> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        let last = { let mut s = self.l.st.lock(); s.readers -= 1; s.readers == 0 };
        if last { self.l.wq.wake_all(); }
    }
}
impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T { unsafe { &*self.l.data.get() } }
}
impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T { unsafe { &mut *self.l.data.get() } }
}
impl<T: ?Sized> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.l.st.lock().writer = false;
        self.l.wq.wake_all();
    }
}

// ---------------- Completion ----------------

/// "Wait until X is done": `complete` may be called from any context (IRQs included).
pub struct Completion { done: SpinLock<usize>, wq: WaitQueue }

const ALL: usize = usize::MAX;

impl Default for Completion { fn default() -> Self { Self::new() } }

impl Completion {
    pub const fn new() -> Completion { Completion { done: SpinLock::new(0), wq: WaitQueue::new() } }

    fn try_take(&self) -> bool {
        let mut d = self.done.lock();
        match *d { 0 => false, ALL => true, _ => { *d -= 1; true } }
    }

    /// Wake one waiter (or let the next `wait` pass).
    pub fn complete(&self) {
        { let mut d = self.done.lock(); if *d != ALL { *d += 1; } }
        self.wq.wake_one();
    }

    /// Wake every waiter, now and in the future (until `reinit`).
    pub fn complete_all(&self) {
        *self.done.lock() = ALL;
        self.wq.wake_all();
    }

    pub fn is_done(&self) -> bool { *self.done.lock() != 0 }
    pub fn reinit(&self) { *self.done.lock() = 0; }

    #[track_caller]
    pub fn wait(&self) { might_sleep(); self.wq.wait_event(|| self.try_take()); }

    #[track_caller]
    pub fn wait_timeout(&self, ns: u64) -> bool { might_sleep(); self.wq.wait_event_timeout(|| self.try_take(), ns) }

    #[track_caller]
    pub fn wait_interruptible(&self) -> Result<(), WaitError> {
        might_sleep();
        self.wq.wait_event_interruptible(|| self.try_take())
    }
}

