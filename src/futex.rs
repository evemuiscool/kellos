//! futex(2): FUTEX_WAIT / FUTEX_WAKE and their BITSET forms, with timeouts.
//!
//! Waiters are kept per key in one table. A private futex (FUTEX_PRIVATE_FLAG) is keyed
//! by (address space, virtual address); a shared one by the physical address of the
//! word, so processes sharing the page (e.g. after fork, before copy-on-write splits it)
//! meet on the same key.
//!
//! No lost wakeups: FUTEX_WAIT compares the word and queues the waiter under the table
//! lock, and FUTEX_WAKE takes the same lock, so a waker that changed the word first
//! either sees the waiter or the waiter sees the new value (EAGAIN).
use crate::process::{self, Pid};
use crate::sync::{SpinLock, WaitQueue};
use crate::syscall::errno::*;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

pub const FUTEX_WAIT: u64 = 0;
pub const FUTEX_WAKE: u64 = 1;
pub const FUTEX_WAIT_BITSET: u64 = 9;
pub const FUTEX_WAKE_BITSET: u64 = 10;
pub const FUTEX_PRIVATE_FLAG: u64 = 128;
pub const FUTEX_CLOCK_REALTIME: u64 = 256;
const BITSET_MATCH_ANY: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Key {
    /// (PML4 physical address, virtual address)
    Private(u64, u64),
    /// Physical address of the word.
    Shared(u64),
}

struct Waiter {
    pid: Pid,
    bitset: u32,
    woken: AtomicBool,
    wq: WaitQueue,
}

/// Lock order: after fs/net locks, before process::SCHED and the memory locks (it reads
/// the user word while held). See sync/mod.rs.
static TABLE: SpinLock<BTreeMap<Key, VecDeque<Arc<Waiter>>>> = SpinLock::new(BTreeMap::new());

/// Number of tasks waiting on any futex (tests).
pub fn waiters() -> usize { TABLE.lock().values().map(|q| q.len()).sum() }

fn key(uaddr: u64, private: bool) -> Result<Key, i64> {
    if uaddr % 4 != 0 { return Err(EINVAL); }
    crate::syscall::check_user(uaddr, 4, false)?;
    if private {
        let l4 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
        Ok(Key::Private(l4, uaddr))
    } else {
        Ok(Key::Shared(crate::syscall::user_phys(uaddr)?))
    }
}

/// futex(uaddr, op, val, timeout, uaddr2, val3)
pub fn sys_futex(uaddr: u64, op: u64, val: u64, timeout: u64, _uaddr2: u64, val3: u64) -> Result<u64, i64> {
    let private = op & FUTEX_PRIVATE_FLAG != 0;
    match op & 127 {
        FUTEX_WAIT => {
            let deadline = if timeout == 0 { None } else {
                // Relative, CLOCK_MONOTONIC.
                let [s, ns]: [u64; 2] = crate::syscall::read_user(timeout)?;
                if ns >= 1_000_000_000 { return Err(EINVAL); }
                Some(crate::time::monotonic_ns().saturating_add(s.saturating_mul(1_000_000_000)).saturating_add(ns))
            };
            wait(uaddr, private, val as u32, BITSET_MATCH_ANY, deadline)
        }
        FUTEX_WAIT_BITSET => {
            if val3 as u32 == 0 { return Err(EINVAL); }
            let deadline = if timeout == 0 { None } else {
                // Absolute, on the clock chosen by FUTEX_CLOCK_REALTIME.
                let [s, ns]: [u64; 2] = crate::syscall::read_user(timeout)?;
                if ns >= 1_000_000_000 { return Err(EINVAL); }
                let at = s.saturating_mul(1_000_000_000).saturating_add(ns);
                Some(if op & FUTEX_CLOCK_REALTIME != 0 {
                    let now = crate::time::realtime_ns();
                    crate::time::monotonic_ns().saturating_add(at.saturating_sub(now))
                } else { at })
            };
            wait(uaddr, private, val as u32, val3 as u32, deadline)
        }
        FUTEX_WAKE => wake(uaddr, private, val as u32, BITSET_MATCH_ANY),
        FUTEX_WAKE_BITSET => {
            if val3 as u32 == 0 { return Err(EINVAL); }
            wake(uaddr, private, val as u32, val3 as u32)
        }
        _ => Err(ENOSYS),
    }
}

fn wait(uaddr: u64, private: bool, val: u32, bitset: u32, deadline: Option<u64>) -> Result<u64, i64> {
    let k = key(uaddr, private)?;
    let w = Arc::new(Waiter { pid: process::current_pid(), bitset, woken: AtomicBool::new(false), wq: WaitQueue::new() });
    {
        let mut t = TABLE.lock();
        // The word can't change under us in a way that matters: a waker must take TABLE.
        let cur = unsafe { core::ptr::read_volatile(uaddr as *const u32) };
        if cur != val { return Err(EAGAIN); }
        t.entry(k).or_default().push_back(w.clone());
    }
    // Restartable only without a timeout (a restart would start the timeout again).
    let intr = if deadline.is_none() { ERESTARTSYS } else { EINTR };
    let r = process::wait_interruptible(&[&w.wq], deadline, intr, || w.woken.load(Ordering::Acquire));
    if w.woken.load(Ordering::Acquire) { return Ok(0); } // woken, even if a signal or the timeout also came
    // Timed out or interrupted: leave the queue (unless a waker just took us off).
    let mut t = TABLE.lock();
    if let Some(q) = t.get_mut(&k) {
        q.retain(|x| !Arc::ptr_eq(x, &w));
        if q.is_empty() { t.remove(&k); }
    }
    drop(t);
    if w.woken.load(Ordering::Acquire) { return Ok(0); }
    match r {
        Ok(true) => Ok(0),
        Ok(false) => Err(ETIMEDOUT),
        Err(e) => Err(e),
    }
}

fn wake(uaddr: u64, private: bool, n: u32, bitset: u32) -> Result<u64, i64> {
    let k = key(uaddr, private)?;
    let mut woken = alloc::vec::Vec::new();
    {
        let mut t = TABLE.lock();
        if let Some(q) = t.get_mut(&k) {
            let mut i = 0;
            while i < q.len() && woken.len() < n as usize {
                if q[i].bitset & bitset != 0 {
                    let w = q.remove(i).unwrap();
                    w.woken.store(true, Ordering::Release);
                    woken.push(w);
                } else { i += 1; }
            }
            if q.is_empty() { t.remove(&k); }
        }
    }
    for w in &woken { w.wq.wake_all(); let _ = w.pid; }
    Ok(woken.len() as u64)
}
