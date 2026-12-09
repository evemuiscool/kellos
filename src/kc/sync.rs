//! Locks, wait queues, timers, work and kernel threads for C.
//!
//! C objects that need a Rust object behind them (wait queues, timers, work items,
//! threads) hold a pointer to it in their `rk` field. Wait queues create theirs lazily
//! (zero-initialised C is valid), the others in their init function; each has a
//! destroy function for objects embedded in memory that is about to be freed.
use crate::kthread::{self, Kthread};
use crate::process;
use crate::sync::spinlock::{c_lock, c_trylock, c_unlock};
use crate::sync::WaitQueue;
use crate::timer::Timer;
use crate::workqueue::{DelayedWork, Work};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ffi::{c_char, c_int, c_long, c_void};
use core::sync::atomic::{AtomicPtr, Ordering};

const ERESTARTSYS: c_long = 512;
const ETIMEDOUT: c_long = 110;

// ---------------- spinlocks ----------------

#[no_mangle]
unsafe extern "C" fn rk_spin_lock(l: *const usize) { unsafe { c_lock(l, false); } }

#[no_mangle]
unsafe extern "C" fn rk_spin_unlock(l: *const usize) { unsafe { c_unlock(l, false) } }

#[no_mangle]
unsafe extern "C" fn rk_spin_trylock(l: *const usize) -> c_int { unsafe { c_trylock(l) as c_int } }

#[no_mangle]
unsafe extern "C" fn rk_spin_lock_irqsave(l: *const usize) -> u64 { unsafe { c_lock(l, true) as u64 } }

#[no_mangle]
unsafe extern "C" fn rk_spin_unlock_irqrestore(l: *const usize, flags: u64) { unsafe { c_unlock(l, flags != 0) } }

// ---------------- wait queues ----------------

/// C's `wait_queue_head_t`: an `Arc<WaitQueue>` from `Arc::into_raw`, or NULL.
#[repr(C)]
pub struct CWaitHead { q: AtomicPtr<WaitQueue> }

/// The queue behind `head`, created if `create`.
pub(crate) unsafe fn queue_of(head: *const CWaitHead, create: bool) -> Option<&'static WaitQueue> {
    let h = unsafe { &*head };
    let q = h.q.load(Ordering::Acquire);
    if !q.is_null() { return Some(unsafe { &*q }); }
    if !create { return None; }
    let new = Arc::into_raw(WaitQueue::new_arc()) as *mut WaitQueue;
    match h.q.compare_exchange(core::ptr::null_mut(), new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => Some(unsafe { &*new }),
        Err(other) => { drop(unsafe { Arc::from_raw(new) }); Some(unsafe { &*other }) }
    }
}

/// A counted reference to the queue behind `head` (poll keeps it past the call).
pub(crate) unsafe fn queue_arc(head: *const CWaitHead) -> Arc<WaitQueue> {
    let q = unsafe { queue_of(head, true) }.unwrap() as *const WaitQueue;
    unsafe { Arc::increment_strong_count(q); Arc::from_raw(q) }
}

#[no_mangle]
unsafe extern "C" fn rk_waitqueue_destroy(head: *const CWaitHead) {
    let q = unsafe { &*head }.q.swap(core::ptr::null_mut(), Ordering::AcqRel);
    if !q.is_null() {
        let q = unsafe { Arc::from_raw(q) };
        assert!(Arc::strong_count(&q) > 1 || !q.has_waiters(), "destroying a C wait queue that has waiters");
    }
}

#[no_mangle]
unsafe extern "C" fn rk_wake_up(head: *const CWaitHead, all: c_int) {
    if let Some(q) = unsafe { queue_of(head, false) } {
        if all != 0 { q.wake_all(); } else { q.wake_one(); }
    }
}

#[no_mangle]
unsafe extern "C" fn waitqueue_active(head: *const CWaitHead) -> bool {
    unsafe { queue_of(head, false) }.is_some_and(|q| q.has_waiters())
}

/// C's `struct rk_wait`: one wait in progress (see `__rk_wait_event` in kernel.h).
#[repr(C)]
pub struct RkWait {
    token: u64,
    queue: *const WaitQueue,
    pub deadline_ns: u64,
    timer: *mut Timer,
    pub interruptible: u32,
    scheduler: u32,
}

#[no_mangle]
unsafe extern "C" fn rk_wait_begin(w: *mut RkWait, head: *const CWaitHead, interruptible: c_int, timeout_ns: u64) {
    let scheduler = process::sched_running();
    if scheduler { crate::sync::percpu::might_sleep(); }
    let q = unsafe { queue_of(head, true) }.unwrap();
    let deadline_ns = if timeout_ns == 0 { 0 } else { crate::time::monotonic_ns().saturating_add(timeout_ns).max(1) };
    unsafe {
        w.write(RkWait {
            token: crate::sync::waitqueue::next_token(), queue: q, deadline_ns, timer: core::ptr::null_mut(),
            interruptible: (interruptible != 0) as u32, scheduler: scheduler as u32,
        });
    }
}

#[no_mangle]
unsafe extern "C" fn rk_wait_prepare(w: *mut RkWait) {
    let w = unsafe { &mut *w };
    if w.scheduler == 0 { return; }
    unsafe { &*w.queue }.add(w.token, process::current_pid());
    process::prepare_sleep(w.interruptible != 0, core::panic::Location::caller());
}

#[no_mangle]
unsafe extern "C" fn rk_wait_sleep(w: *mut RkWait) -> c_long {
    let w = unsafe { &mut *w };
    let passed = w.deadline_ns != 0 && crate::time::monotonic_ns() >= w.deadline_ns;
    if w.scheduler == 0 {
        // Early boot / no scheduler: poll (wait_on does the same).
        if passed { return -ETIMEDOUT; }
        if x86_64::instructions::interrupts::are_enabled() { x86_64::instructions::hlt(); } else { crate::sync::cpu_relax(); }
        return 0;
    }
    if w.interruptible != 0 && process::signal_pending() { return -ERESTARTSYS; }
    if passed { return -ETIMEDOUT; }
    if w.deadline_ns != 0 {
        if w.timer.is_null() { w.timer = Box::into_raw(Box::new(process::sleep_timer())); }
        let t = unsafe { &*w.timer };
        if !(t.pending() && t.expires() <= w.deadline_ns) { t.mod_timer(w.deadline_ns); }
    }
    process::sleep();
    0
}

#[no_mangle]
unsafe extern "C" fn rk_wait_end(w: *mut RkWait) {
    let w = unsafe { &mut *w };
    if w.scheduler != 0 {
        process::finish_sleep();
        unsafe { &*w.queue }.remove(w.token);
    }
    // The sleep timer stays armed: firing with nobody waiting is a harmless spurious wakeup.
    if !w.timer.is_null() { drop(unsafe { Box::from_raw(w.timer) }); w.timer = core::ptr::null_mut(); }
}

// ---------------- timers ----------------

#[repr(C)]
pub struct CTimer {
    rk: *mut Timer,
    pub function: Option<unsafe extern "C" fn(*mut CTimer)>,
}

unsafe fn timer<'a>(t: *const CTimer) -> &'a Timer {
    let p = unsafe { (*t).rk };
    assert!(!p.is_null(), "C timer {:p} used before timer_setup", t);
    unsafe { &*p }
}

#[no_mangle]
unsafe extern "C" fn rk_timer_setup(t: *mut CTimer, f: Option<unsafe extern "C" fn(*mut CTimer)>) {
    let addr = t as usize;
    unsafe {
        if !(*t).rk.is_null() { timer_destroy(t); }
        (*t).function = f;
        (*t).rk = Box::into_raw(Box::new(Timer::new("C timer", move || {
            let t = addr as *mut CTimer;
            if let Some(f) = (*t).function { f(t) }
        })));
    }
}

#[no_mangle]
unsafe extern "C" fn mod_timer_ns(t: *mut CTimer, deadline_ns: u64) -> bool { unsafe { timer(t) }.mod_timer(deadline_ns) }

#[no_mangle]
unsafe extern "C" fn timer_pending(t: *const CTimer) -> bool { unsafe { timer(t) }.pending() }

#[no_mangle]
unsafe extern "C" fn timer_delete(t: *mut CTimer) -> bool { unsafe { timer(t) }.del_timer() }

#[no_mangle]
unsafe extern "C" fn timer_delete_sync(t: *mut CTimer) -> bool { unsafe { timer(t) }.del_timer_sync() }

#[no_mangle]
unsafe extern "C" fn timer_destroy(t: *mut CTimer) {
    let p = unsafe { core::mem::replace(&mut (*t).rk, core::ptr::null_mut()) };
    if p.is_null() { return; }
    let b = unsafe { Box::from_raw(p) };
    b.del_timer_sync();
}

// ---------------- work ----------------

#[repr(C)]
pub struct CWork {
    rk: *mut Work,
    pub func: Option<unsafe extern "C" fn(*mut CWork)>,
}

#[repr(C)]
pub struct CDelayedWork {
    work: CWork,
    pub rk: *mut DelayedWork,
}

fn c_work_fn(addr: usize) -> impl Fn() + Send + Sync + 'static {
    move || unsafe {
        let w = addr as *mut CWork;
        if let Some(f) = (*w).func { f(w) }
    }
}

unsafe fn work<'a>(w: *const CWork) -> &'a Work {
    let p = unsafe { (*w).rk };
    assert!(!p.is_null(), "C work {:p} used before INIT_WORK", w);
    unsafe { &*p }
}

#[no_mangle]
unsafe extern "C" fn rk_init_work(w: *mut CWork, f: Option<unsafe extern "C" fn(*mut CWork)>) {
    unsafe {
        (*w).func = f;
        (*w).rk = Box::into_raw(Box::new(Work::new("C work", c_work_fn(w as usize))));
    }
}

#[no_mangle]
unsafe extern "C" fn schedule_work(w: *mut CWork) -> bool { unsafe { work(w) }.queue() }

#[no_mangle]
unsafe extern "C" fn cancel_work_sync(w: *mut CWork) -> bool { unsafe { work(w) }.cancel_sync() }

#[no_mangle]
unsafe extern "C" fn work_pending(w: *mut CWork) -> bool { unsafe { work(w) }.is_pending() }

#[no_mangle]
extern "C" fn flush_scheduled_work() { crate::workqueue::flush_workqueue(); }

#[no_mangle]
unsafe extern "C" fn destroy_work(w: *mut CWork) {
    let p = unsafe { core::mem::replace(&mut (*w).rk, core::ptr::null_mut()) };
    if !p.is_null() { let b = unsafe { Box::from_raw(p) }; b.cancel_sync(); }
}

#[no_mangle]
unsafe extern "C" fn rk_init_delayed_work(w: *mut CDelayedWork, f: Option<unsafe extern "C" fn(*mut CWork)>) {
    unsafe {
        let inner = &raw mut (*w).work;
        (*inner).func = f;
        let dw = Box::into_raw(Box::new(DelayedWork::new("C delayed work", c_work_fn(inner as usize))));
        (*w).rk = dw;
        // work_pending(&dw->work) etc. see the inner Work (owned by the DelayedWork).
        (*inner).rk = &raw mut (*dw).work;
    }
}

unsafe fn dwork<'a>(w: *const CDelayedWork) -> &'a DelayedWork {
    let p = unsafe { (*w).rk };
    assert!(!p.is_null(), "C delayed work {:p} used before INIT_DELAYED_WORK", w);
    unsafe { &*p }
}

#[no_mangle]
unsafe extern "C" fn schedule_delayed_work_ms(w: *mut CDelayedWork, ms: u32) -> bool { unsafe { dwork(w) }.queue(ms as u64) }

#[no_mangle]
unsafe extern "C" fn cancel_delayed_work_sync(w: *mut CDelayedWork) -> bool { unsafe { dwork(w) }.cancel_sync() }

#[no_mangle]
unsafe extern "C" fn destroy_delayed_work(w: *mut CDelayedWork) {
    let p = unsafe { core::mem::replace(&mut (*w).rk, core::ptr::null_mut()) };
    if p.is_null() { return; }
    unsafe { (*w).work.rk = core::ptr::null_mut(); }
    let b = unsafe { Box::from_raw(p) };
    b.cancel_sync();
}

// ---------------- kernel threads ----------------

/// C's opaque `struct task_struct`.
pub struct CTask(Kthread);

#[no_mangle]
unsafe extern "C" fn rk_kthread_create(f: Option<unsafe extern "C" fn(*mut c_void) -> c_int>, data: *mut c_void, name: *const c_char, cpu: c_int) -> *mut CTask {
    let Some(f) = f else { return (-22isize) as *mut CTask };
    let name = String::from(unsafe { super::cstr(name) });
    if cpu >= 0 && !crate::sync::percpu::is_online(cpu as usize) { return (-22isize) as *mut CTask; }
    let data = data as usize;
    let body = move || unsafe { f(data as *mut c_void) };
    let t = if cpu >= 0 { kthread::spawn_on(cpu as usize, &name, body) } else { kthread::spawn(&name, body) };
    Box::into_raw(Box::new(CTask(t)))
}

#[no_mangle]
extern "C" fn kthread_should_stop() -> bool { kthread::kthread_should_stop() }

#[no_mangle]
unsafe extern "C" fn kthread_stop(t: *mut CTask) -> c_int {
    let t = unsafe { Box::from_raw(t) };
    t.0.stop()
}

#[no_mangle]
unsafe extern "C" fn wake_up_process(t: *mut CTask) { unsafe { &*t }.0.wake(); }

#[no_mangle]
unsafe extern "C" fn task_pid_nr(t: *mut CTask) -> c_int { unsafe { &*t }.0.pid as c_int }

#[no_mangle]
extern "C" fn rk_current_pid() -> c_int { process::current_pid() as c_int }

#[no_mangle]
extern "C" fn schedule() { process::schedule(); }

#[no_mangle]
extern "C" fn cond_resched() {
    if crate::sync::percpu::need_resched() && !crate::sync::percpu::in_atomic() && process::sched_running() { process::schedule(); }
}

#[no_mangle]
unsafe extern "C" fn on_each_cpu(f: Option<unsafe extern "C" fn(*mut c_void)>, info: *mut c_void, _wait: c_int) {
    let Some(f) = f else { return };
    crate::sync::percpu::might_sleep();
    let info = info as usize;
    let threads: Vec<Kthread> = crate::sync::percpu::online_cpus()
        .map(|cpu| kthread::spawn_on(cpu, "on_each_cpu", move || {
            x86_64::instructions::interrupts::without_interrupts(|| unsafe { f(info as *mut c_void) });
            0
        }))
        .collect();
    for t in threads { t.stop(); }
}
