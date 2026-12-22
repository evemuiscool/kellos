//! futex(2): FUTEX_WAIT / FUTEX_WAKE and their BITSET forms, with timeouts;
//! FUTEX_REQUEUE / FUTEX_CMP_REQUEUE and FUTEX_WAKE_OP (condition variables, older
//! glibc). Priority-inheritance futexes (FUTEX_LOCK_PI, LOCK_PI2, TRYLOCK_PI,
//! UNLOCK_PI): the ownership protocol only, with no priority boosting (the scheduler has
//! no priorities to lend). REQUEUE_PI is not supported (ENOSYS); glibc's condition
//! variables don't use it.
//!
//! Waiters are kept per key in one table. A private futex (FUTEX_PRIVATE_FLAG) is keyed
//! by (address space, virtual address); a shared one by the physical address of the
//! word, so processes sharing the page (e.g. after fork, before copy-on-write splits it)
//! meet on the same key. Threads share an address space, so they meet on either.
//!
//! No lost wakeups: FUTEX_WAIT compares the word and queues the waiter under the table
//! lock, and FUTEX_WAKE takes the same lock, so a waker that changed the word first
//! either sees the waiter or the waiter sees the new value (EAGAIN).
//!
//! Also here: robust futex lists (set_robust_list), walked when a thread exits so
//! waiters on mutexes it held see FUTEX_OWNER_DIED.
use crate::process::{self, Pid};
use crate::sync::{SpinLock, WaitQueue};
use crate::syscall::errno::*;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

pub const FUTEX_WAIT: u64 = 0;
pub const FUTEX_WAKE: u64 = 1;
pub const FUTEX_REQUEUE: u64 = 3;
pub const FUTEX_CMP_REQUEUE: u64 = 4;
pub const FUTEX_WAKE_OP: u64 = 5;
pub const FUTEX_LOCK_PI: u64 = 6;
pub const FUTEX_UNLOCK_PI: u64 = 7;
pub const FUTEX_TRYLOCK_PI: u64 = 8;
pub const FUTEX_WAIT_BITSET: u64 = 9;
pub const FUTEX_LOCK_PI2: u64 = 13;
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
    /// The key it is queued under (requeue moves it). Only changed under TABLE.
    key: SpinLock<Key>,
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
pub fn sys_futex(uaddr: u64, op: u64, val: u64, timeout: u64, uaddr2: u64, val3: u64) -> Result<u64, i64> {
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
        // The timeout argument carries the number to requeue.
        FUTEX_REQUEUE => requeue(uaddr, uaddr2, private, val as u32, timeout as u32, None),
        FUTEX_CMP_REQUEUE => requeue(uaddr, uaddr2, private, val as u32, timeout as u32, Some(val3 as u32)),
        FUTEX_WAKE_OP => wake_op(uaddr, uaddr2, private, val as u32, timeout as u32, val3 as u32),
        FUTEX_LOCK_PI | FUTEX_LOCK_PI2 => {
            // Absolute. LOCK_PI's clock is always CLOCK_REALTIME (and FUTEX_CLOCK_REALTIME
            // is refused with it, as on Linux); LOCK_PI2's is CLOCK_MONOTONIC unless asked.
            let realtime = op & 127 == FUTEX_LOCK_PI || op & FUTEX_CLOCK_REALTIME != 0;
            if op & 127 == FUTEX_LOCK_PI && op & FUTEX_CLOCK_REALTIME != 0 { return Err(ENOSYS); }
            let deadline = if timeout == 0 { None } else {
                let [s, ns]: [u64; 2] = crate::syscall::read_user(timeout)?;
                if ns >= 1_000_000_000 { return Err(EINVAL); }
                let at = s.saturating_mul(1_000_000_000).saturating_add(ns);
                Some(if realtime {
                    let now = crate::time::realtime_ns();
                    crate::time::monotonic_ns().saturating_add(at.saturating_sub(now))
                } else { at })
            };
            lock_pi(uaddr, private, deadline, false)
        }
        FUTEX_TRYLOCK_PI => lock_pi(uaddr, private, None, true),
        FUTEX_UNLOCK_PI => unlock_pi(uaddr, private),
        _ => Err(ENOSYS),
    }
}

fn wait(uaddr: u64, private: bool, val: u32, bitset: u32, deadline: Option<u64>) -> Result<u64, i64> {
    let k = key(uaddr, private)?;
    let w = Arc::new(Waiter { pid: process::current_pid(), bitset, woken: AtomicBool::new(false), key: SpinLock::new(k), wq: WaitQueue::new() });
    {
        // The word can't change under us in a way that matters: a waker must take TABLE.
        // It may have gone since `key` faulted it in (reclaimed, or unmapped by another
        // thread): then fault it in again outside the lock (EFAULT if it's gone for good).
        let mut t = loop {
            let t = TABLE.lock();
            match crate::uaccess::load_u32(uaddr) {
                Ok(cur) if cur != val => return Err(EAGAIN),
                Ok(_) => break t,
                Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, false)?; }
            }
        };
        t.entry(k).or_default().push_back(w.clone());
    }
    // Restartable only without a timeout (a restart would start the timeout again).
    let intr = if deadline.is_none() { ERESTARTSYS } else { EINTR };
    let r = process::wait_interruptible(&[&w.wq], deadline, intr, || w.woken.load(Ordering::Acquire));
    if w.woken.load(Ordering::Acquire) { return Ok(0); } // woken, even if a signal or the timeout also came
    // Timed out or interrupted: leave the queue (unless a waker just took us off). A
    // requeue may have moved us to another key.
    let mut t = TABLE.lock();
    let k = *w.key.lock();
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
    let mut woken = Vec::new();
    {
        let mut t = TABLE.lock();
        take_waiters(&mut t, k, n, bitset, &mut woken);
    }
    let count = woken.len() as u64;
    wake_list(woken);
    Ok(count)
}

/// Take up to `n` waiters on `k` whose bitset matches, marking them woken.
fn take_waiters(t: &mut BTreeMap<Key, VecDeque<Arc<Waiter>>>, k: Key, n: u32, bitset: u32, out: &mut Vec<Arc<Waiter>>) {
    let Some(q) = t.get_mut(&k) else { return };
    let mut taken = 0;
    let mut i = 0;
    while i < q.len() && taken < n {
        if q[i].bitset & bitset != 0 {
            let w = q.remove(i).unwrap();
            w.woken.store(true, Ordering::Release);
            out.push(w);
            taken += 1;
        } else { i += 1; }
    }
    if q.is_empty() { t.remove(&k); }
}

/// Wake waiters taken off the table (after dropping it: waking takes the scheduler).
fn wake_list(woken: Vec<Arc<Waiter>>) {
    for w in &woken { w.wq.wake_all(); let _ = w.pid; }
}

/// FUTEX_REQUEUE / FUTEX_CMP_REQUEUE: wake `n` waiters on `uaddr`, move up to `n2` of
/// the rest to `uaddr2`. CMP: only if `*uaddr` is still `cmp` (else EAGAIN).
fn requeue(uaddr: u64, uaddr2: u64, private: bool, n: u32, n2: u32, cmp: Option<u32>) -> Result<u64, i64> {
    let k1 = key(uaddr, private)?;
    let k2 = key(uaddr2, private)?;
    let mut woken = Vec::new();
    let mut moved = 0u64;
    {
        // As in `wait`: refault and retry if the word went away.
        let mut t = loop {
            let t = TABLE.lock();
            let Some(c) = cmp else { break t };
            match crate::uaccess::load_u32(uaddr) {
                Ok(cur) if cur != c => return Err(EAGAIN),
                Ok(_) => break t,
                Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, false)?; }
            }
        };
        take_waiters(&mut t, k1, n, BITSET_MATCH_ANY, &mut woken);
        if k1 != k2 {
            let mut movers = Vec::new();
            if let Some(q) = t.get_mut(&k1) {
                while moved < n2 as u64 {
                    let Some(w) = q.pop_front() else { break };
                    *w.key.lock() = k2;
                    movers.push(w);
                    moved += 1;
                }
                if q.is_empty() { t.remove(&k1); }
            }
            if !movers.is_empty() { t.entry(k2).or_default().extend(movers); }
        }
    }
    let count = woken.len() as u64;
    wake_list(woken);
    // CMP_REQUEUE returns woken + requeued; REQUEUE just the woken.
    Ok(if cmp.is_some() { count + moved } else { count })
}

/// FUTEX_WAKE_OP: atomically `old = *uaddr2; *uaddr2 = old OP arg`, wake `n` on uaddr,
/// and if `old CMP cmparg` also `n2` on uaddr2.
fn wake_op(uaddr: u64, uaddr2: u64, private: bool, n: u32, n2: u32, encoded: u32) -> Result<u64, i64> {
    let k1 = key(uaddr, private)?;
    crate::syscall::check_user(uaddr2, 4, true)?;
    let k2 = key(uaddr2, private)?;
    let op = (encoded >> 28) & 7;
    let shift = encoded & (8 << 28) != 0;
    let cmp = (encoded >> 24) & 15;
    let mut oparg = (encoded >> 12) & 0xfff;
    let cmparg = encoded & 0xfff;
    // Sign-extend the 12-bit arguments.
    if oparg & 0x800 != 0 { oparg |= !0xfff; }
    let cmparg = if cmparg & 0x800 != 0 { cmparg | !0xfff } else { cmparg } as i32;
    if shift { if oparg > 31 { return Err(EINVAL); } oparg = 1 << oparg; }
    let mut woken = Vec::new();
    {
        if op > 4 { return Err(ENOSYS); }
        let apply = |v: u32| match op {
            0 => oparg,                // SET
            1 => v.wrapping_add(oparg), // ADD
            2 => v | oparg,            // OR
            3 => v & !oparg,           // ANDN
            _ => v ^ oparg,            // XOR
        };
        // As in `wait`: refault and retry if the word went away.
        let (mut t, old) = loop {
            let t = TABLE.lock();
            match crate::uaccess::update_u32(uaddr2, apply) {
                Ok(old) => break (t, old as i32),
                Err(_) => { drop(t); crate::syscall::check_user(uaddr2, 4, true)?; }
            }
        };
        let hit = match cmp {
            0 => old == cmparg, 1 => old != cmparg, 2 => old < cmparg,
            3 => old <= cmparg, 4 => old > cmparg, 5 => old >= cmparg,
            _ => return Err(ENOSYS),
        };
        take_waiters(&mut t, k1, n, BITSET_MATCH_ANY, &mut woken);
        if hit { take_waiters(&mut t, k2, n2, BITSET_MATCH_ANY, &mut woken); }
    }
    let count = woken.len() as u64;
    wake_list(woken);
    Ok(count)
}

/// Is `tid` a live thread (a PI futex's owner must be)?
fn thread_alive(tid: u32) -> bool {
    crate::pidns::arg(tid as u64).is_some_and(|t| process::with_sched(|s| s.procs.get(&t).is_some_and(|p| !p.is_dead())))
}

/// FUTEX_LOCK_PI / LOCK_PI2 / TRYLOCK_PI. The word holds the owner's TID, plus
/// FUTEX_WAITERS while anyone sleeps here (so its unlock comes to the kernel) and
/// FUTEX_OWNER_DIED once a robust owner died holding it (kept for the next owner, so
/// glibc reports EOWNERDEAD). A free word is taken for the caller; otherwise the caller
/// sets FUTEX_WAITERS, sleeps until an unlock (or a dying owner) wakes it, and tries
/// again. No handoff: a woken waiter competes like anyone else, which is what keeps
/// timeouts and robust cleanup simple. Returns 0 holding the lock.
fn lock_pi(uaddr: u64, private: bool, deadline: Option<u64>, try_only: bool) -> Result<u64, i64> {
    let k = key(uaddr, private)?;
    crate::syscall::check_user(uaddr, 4, true)?;
    let me = crate::pidns::my_tid() as u32; // what user space knows us as
    loop {
        let w;
        {
            let mut t = TABLE.lock();
            let v = match crate::uaccess::load_u32(uaddr) {
                Ok(v) => v,
                Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, true)?; continue; }
            };
            let owner = v & FUTEX_TID_MASK;
            if owner == 0 {
                let waiting = t.get(&k).is_some_and(|q| !q.is_empty());
                let new = me | (v & FUTEX_OWNER_DIED) | if waiting { FUTEX_WAITERS } else { 0 };
                match crate::uaccess::cmpxchg_u32(uaddr, v, new) {
                    Ok(cur) if cur == v => return Ok(0),
                    Ok(_) => continue,
                    Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, true)?; continue; }
                }
            }
            if owner == me { return Err(EDEADLK); }
            if try_only { return Err(EAGAIN); }
            // An owner that is gone without robust cleanup can never unlock it. But it may
            // have unlocked in user space (no syscall, so TABLE doesn't stop it) and exited
            // since we read the word: then the word has changed, so look again (Linux's
            // handle_exit_race).
            if !thread_alive(owner) {
                match crate::uaccess::load_u32(uaddr) {
                    Ok(cur) if cur != v => continue,
                    _ => return Err(ESRCH),
                }
            }
            if v & FUTEX_WAITERS == 0 {
                match crate::uaccess::cmpxchg_u32(uaddr, v, v | FUTEX_WAITERS) {
                    Ok(cur) if cur == v => {}
                    Ok(_) => continue,
                    Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, true)?; continue; }
                }
            }
            w = Arc::new(Waiter { pid: process::current_pid(), bitset: BITSET_MATCH_ANY, woken: AtomicBool::new(false), key: SpinLock::new(k), wq: WaitQueue::new() });
            t.entry(k).or_default().push_back(w.clone());
        }
        // Linux restarts an interrupted LOCK_PI whatever the timeout (it is absolute).
        let r = process::wait_interruptible(&[&w.wq], deadline, ERESTARTSYS, || w.woken.load(Ordering::Acquire));
        if w.woken.load(Ordering::Acquire) { continue; }
        let mut t = TABLE.lock();
        if let Some(q) = t.get_mut(&k) {
            q.retain(|x| !Arc::ptr_eq(x, &w));
            if q.is_empty() { t.remove(&k); }
        }
        drop(t);
        if w.woken.load(Ordering::Acquire) { continue; }
        match r {
            Ok(true) => continue,
            Ok(false) => return Err(ETIMEDOUT),
            Err(e) => return Err(e),
        }
    }
}

/// FUTEX_UNLOCK_PI: the caller must own the word. It becomes free (FUTEX_WAITERS kept
/// while others still sleep, so their unlock comes here too) and one waiter is woken
/// to take it.
fn unlock_pi(uaddr: u64, private: bool) -> Result<u64, i64> {
    let k = key(uaddr, private)?;
    crate::syscall::check_user(uaddr, 4, true)?;
    let me = crate::pidns::my_tid() as u32; // what user space knows us as
    let mut woken = Vec::new();
    {
        let mut t = loop {
            let t = TABLE.lock();
            let v = match crate::uaccess::load_u32(uaddr) {
                Ok(v) => v,
                Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, true)?; continue; }
            };
            if v & FUTEX_TID_MASK != me { return Err(EPERM); }
            let others = t.get(&k).map_or(0, |q| q.len()) > 1;
            let new = if others { FUTEX_WAITERS } else { 0 };
            match crate::uaccess::cmpxchg_u32(uaddr, v, new) {
                Ok(cur) if cur == v => break t,
                Ok(_) => continue,
                Err(_) => { drop(t); crate::syscall::check_user(uaddr, 4, true)?; }
            }
        };
        take_waiters(&mut t, k, 1, BITSET_MATCH_ANY, &mut woken);
    }
    wake_list(woken);
    Ok(0)
}

/// Wake up to `n` waiters on the current process's word `uaddr`, whether they wait on
/// it as a private or a shared futex (the kernel's own wakes: thread exit for
/// pthread_join, robust futexes).
pub fn wake_any(uaddr: u64, n: u32) {
    let mut woken = Vec::new();
    let keys = [key(uaddr, true), key(uaddr, false)];
    {
        let mut t = TABLE.lock();
        for k in keys.into_iter().flatten() {
            let left = n - woken.len() as u32;
            take_waiters(&mut t, k, left, BITSET_MATCH_ANY, &mut woken);
        }
    }
    wake_list(woken);
}

const FUTEX_WAITERS: u32 = 0x8000_0000;
const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
const FUTEX_TID_MASK: u32 = 0x3fff_ffff;
/// Entries walked at most (Linux's ROBUST_LIST_LIMIT): the list is user memory.
const ROBUST_LIST_LIMIT: usize = 2048;

/// A thread holding robust mutexes exits (or execs): mark each one it owns
/// FUTEX_OWNER_DIED and wake a waiter. `head` is its `struct robust_list_head
/// { next, futex_offset, list_op_pending }`; entries' low bit flags PI mutexes. A 32-bit
/// program's list has 32-bit fields.
pub fn exit_robust_list(head: u64, tid: u32) {
    use crate::syscall::read_user;
    let is32 = crate::compat::current_is_32bit();
    let [first, offset, pending] = if is32 {
        let Ok([f, o, p]) = read_user::<[u32; 3]>(head) else { return };
        [f as u64, o as u64, p as u64]
    } else {
        let Ok(h) = read_user::<[u64; 3]>(head) else { return };
        h
    };
    // A 32-bit program's addresses wrap at 4 GiB.
    let at = |e: u64| if is32 { e.wrapping_add(offset) as u32 as u64 } else { e.wrapping_add(offset) };
    let mut entry = first & !1;
    let pending = pending & !1;
    for _ in 0..ROBUST_LIST_LIMIT {
        if entry == head || entry == 0 { break; }
        let next = if is32 { read_user::<u32>(entry).map(u64::from) } else { read_user::<u64>(entry) };
        let Ok(next) = next else { break };
        if entry != pending { futex_died(at(entry), tid); }
        entry = next & !1;
    }
    if pending != 0 { futex_died(at(pending), tid); }
}

fn futex_died(uaddr: u64, tid: u32) {
    if uaddr % 4 != 0 || crate::syscall::check_user(uaddr, 4, true).is_err() { return; }
    let Ok(mut v) = crate::uaccess::load_u32(uaddr) else { return };
    loop {
        if v & FUTEX_TID_MASK != tid { return; }
        let new = (v & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
        match crate::uaccess::cmpxchg_u32(uaddr, v, new) {
            Ok(cur) if cur == v => break,
            Ok(cur) => v = cur,
            Err(_) => return,
        }
    }
    if v & FUTEX_WAITERS != 0 { wake_any(uaddr, 1); }
}
