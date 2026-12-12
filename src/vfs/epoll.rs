//! epoll (Linux's fs/eventpoll.c): epoll_create1, epoll_ctl, epoll_wait/pwait/pwait2.
//!
//! An epoll instance is a set of watched (fd, open file) pairs ("items") and a ready
//! list. Each item hangs a callback on every wait queue its file polls on
//! (`FileOps::poll_queues`); a wakeup of any of them puts the item on the ready list
//! (once) and wakes whoever waits on the epoll. epoll_wait takes the ready list and asks
//! each item's file for its readiness (`FileOps::poll`): items with nothing to report
//! fall off, the rest are returned. Level-triggered items then go back on the list
//! (at the end, so busy fds don't starve the others); edge-triggered ones stay off
//! until their file's next wakeup; one-shot ones are disarmed until EPOLL_CTL_MOD.
//!
//! The callbacks don't know which event a wakeup was for (Linux passes a key), so an
//! edge-triggered item can be reported again on any wakeup of its file while it is
//! still ready, e.g. after a read that left data behind. That is within the contract
//! (edge-triggered users read until EAGAIN), just less frugal than Linux.
//!
//! Items don't keep their files open. Like Linux, closing the last fd of an open file
//! takes it out of every epoll; here that happens lazily: the item's file is gone
//! (`Weak`), so it is never reported and is dropped at the next epoll_ctl/epoll_wait.
//!
//! An epoll fd is itself pollable (readable while it has events), so epolls nest;
//! adding one that would make a loop, or nest deeper than 5, is ELOOP.
//!
//! Locks: `Ep::items` (sleeping) is only for epoll_ctl and reaping. The ready list is
//! an IRQ-safe spinlock: callbacks run in whatever context woke the queue. Its
//! capacity is kept at least the item count, so a callback doesn't allocate.
use super::file::{File, FileOps, PollState, PollWait};
use super::syscalls::{get_file, install_fd, SysResult};
use super::{FileRef, Result, O_CLOEXEC, O_RDWR};
use crate::process;
use crate::sync::{Mutex, SpinLock, SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{check_user, copy_to_user, read_user};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub const EPOLLIN: u32 = 0x1;
pub const EPOLLPRI: u32 = 0x2;
pub const EPOLLOUT: u32 = 0x4;
pub const EPOLLERR: u32 = 0x8;
pub const EPOLLHUP: u32 = 0x10;
pub const EPOLLRDNORM: u32 = 0x40;
pub const EPOLLRDBAND: u32 = 0x80;
pub const EPOLLWRNORM: u32 = 0x100;
pub const EPOLLWRBAND: u32 = 0x200;
pub const EPOLLMSG: u32 = 0x400;
pub const EPOLLRDHUP: u32 = 0x2000;
pub const EPOLLEXCLUSIVE: u32 = 1 << 28;
pub const EPOLLWAKEUP: u32 = 1 << 29;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;
/// What a one-shot item keeps once it has fired: no events.
const PRIVATE_BITS: u32 = EPOLLWAKEUP | EPOLLONESHOT | EPOLLET | EPOLLEXCLUSIVE;
/// The only flags EPOLLEXCLUSIVE may come with.
const EXCLUSIVE_OK: u32 = EPOLLIN | EPOLLOUT | EPOLLERR | EPOLLHUP | EPOLLWAKEUP | EPOLLET | EPOLLEXCLUSIVE;

const EPOLL_CTL_ADD: u64 = 1;
const EPOLL_CTL_DEL: u64 = 2;
const EPOLL_CTL_MOD: u64 = 3;

/// Deepest chain of epolls watching epolls (Linux's EP_MAX_NESTS).
const MAX_NESTS: usize = 4;
/// sizeof(struct epoll_event) on x86_64 (packed: u32 events, u64 data).
const EVENT_SIZE: u64 = 12;

/// The part of an epoll its items' callbacks touch.
struct Core {
    ready: SpinLock<VecDeque<Arc<Item>>>,
    /// epoll_wait sleeps here; so do poll()/select() and outer epolls watching this one.
    wq: Arc<WaitQueue>,
}

struct Item {
    file: Weak<File>,
    /// (events, data) as set by EPOLL_CTL_ADD/MOD (events with EPOLLERR|EPOLLHUP added).
    ev: SpinLockNoIrq<(u32, u64)>,
    /// On the ready list. Changed only with the ready list locked.
    queued: AtomicBool,
    /// Deleted (or its file closed): skip it if it is still on the ready list.
    removed: AtomicBool,
    socket: bool,
    /// Our callback's token on each of `queues`.
    token: u64,
    queues: Vec<PollWait>,
    core: Arc<Core>,
}

impl Item {
    /// Put it on the ready list (if not already) and wake the epoll's waiters. Any
    /// context: this is the wait-queue callback.
    fn queue(&self, me: &Arc<Item>) {
        {
            let mut r = self.core.ready.lock();
            if !self.queued.swap(true, Ordering::Relaxed) { r.push_back(me.clone()); }
        }
        self.core.wq.wake_all();
    }

    fn unregister(&self) {
        self.removed.store(true, Ordering::Relaxed);
        for q in &self.queues {
            match q { PollWait::Static(s) => s.remove(self.token), PollWait::Shared(a) => a.remove(self.token) }
        }
    }
}

pub struct Ep {
    core: Arc<Core>,
    /// Keyed by (fd, open file): the same file under two fds is two items.
    items: Mutex<BTreeMap<(i32, usize), Arc<Item>>>,
    sockets: AtomicUsize,
    /// Items (the ready list's capacity must stay at least this).
    count: AtomicUsize,
}

/// Serializes adding an epoll to an epoll, so two such adds can't each miss the loop
/// the other one closes (Linux's epnested_mutex).
static NEST: Mutex<()> = Mutex::new(());

impl Ep {
    fn new() -> Arc<Ep> {
        Arc::new(Ep {
            core: Arc::new(Core { ready: SpinLock::new(VecDeque::new()), wq: WaitQueue::new_arc() }),
            items: Mutex::new(BTreeMap::new()),
            sockets: AtomicUsize::new(0),
            count: AtomicUsize::new(0),
        })
    }

    /// Forget an item: off its files' queues; the ready list drops it when it meets it.
    fn forget(&self, it: &Item) {
        it.unregister();
        self.count.fetch_sub(1, Ordering::Relaxed);
        if it.socket { self.sockets.fetch_sub(1, Ordering::Relaxed); }
    }

    /// Drop the items whose files have been closed.
    fn reap(&self) {
        let mut items = self.items.lock();
        items.retain(|_, it| {
            let alive = it.file.strong_count() > 0;
            if !alive { self.forget(it); }
            alive
        });
    }

    /// Everything off every queue (the epoll file is being closed). The ready list
    /// and the items point at each other: emptying both breaks the cycles.
    fn shutdown(&self) {
        let items = core::mem::take(&mut *self.items.lock());
        for it in items.values() { self.forget(it); }
        let ready = core::mem::take(&mut *self.core.ready.lock());
        drop(ready);
        drop(items);
    }

    /// Take up to `max` events off the ready list. `dead`: an item's file was closed.
    fn scan(&self, max: usize, dead: &mut bool) -> Vec<(u32, u64)> {
        // The list we leave behind must have room for every item: allocate it first.
        let fresh = VecDeque::with_capacity(self.count.load(Ordering::Relaxed) + 8);
        let list = {
            let mut r = self.core.ready.lock();
            let list = core::mem::replace(&mut *r, fresh);
            for it in &list { it.queued.store(false, Ordering::Relaxed); }
            list
        };
        let mut out = Vec::new();
        let mut back = Vec::new(); // not looked at (out is full): front of the list
        let mut again = Vec::new(); // level-triggered: end of the list
        for it in list {
            if out.len() >= max { back.push(it); continue; }
            if it.removed.load(Ordering::Relaxed) { continue; }
            let Some(f) = it.file.upgrade() else { *dead = true; continue };
            let (ev, data) = *it.ev.lock();
            let rev = revents(&f, ev);
            drop(f);
            if rev == 0 { continue; }
            out.push((rev, data));
            if ev & EPOLLONESHOT != 0 {
                it.ev.lock().0 &= PRIVATE_BITS;
            } else if ev & EPOLLET == 0 {
                again.push(it);
            }
        }
        if !back.is_empty() || !again.is_empty() {
            let mut r = self.core.ready.lock();
            for it in back.into_iter().rev() {
                if !it.queued.swap(true, Ordering::Relaxed) { r.push_front(it); }
            }
            for it in again {
                if !it.queued.swap(true, Ordering::Relaxed) { r.push_back(it); }
            }
        }
        out
    }

    /// Grow the ready list to hold every item (after an add).
    fn reserve(&self) {
        let n = self.count.load(Ordering::Relaxed) + 8;
        loop {
            let len = {
                let r = self.core.ready.lock();
                if r.capacity() >= n { return; }
                r.len()
            };
            // Allocate outside the lock, then move the queued items over.
            let mut bigger = VecDeque::with_capacity(n.max(len + 8));
            let mut r = self.core.ready.lock();
            if r.len() > bigger.capacity() { continue; }
            bigger.extend(r.drain(..));
            let old = core::mem::replace(&mut *r, bigger);
            drop(r);
            drop(old);
            return;
        }
    }

    /// Whether anything on the ready list has an event now (poll on the epoll fd).
    fn has_events(&self) -> bool {
        let list: Vec<Arc<Item>> = self.core.ready.lock().iter().cloned().collect();
        list.iter().any(|it| {
            if it.removed.load(Ordering::Relaxed) { return false; }
            let Some(f) = it.file.upgrade() else { return false };
            let ev = it.ev.lock().0;
            revents(&f, ev) != 0
        })
    }

    fn ctl(&self, op: u64, fd: i32, tf: FileRef, ev: u32, data: u64) -> Result<()> {
        let key = (fd, Arc::as_ptr(&tf) as usize);
        match op {
            EPOLL_CTL_ADD => {
                let nested = ep_of(&tf);
                if let Some(child) = &nested {
                    if ev & EPOLLEXCLUSIVE != 0 { return Err(EINVAL); }
                    let _n = NEST.lock();
                    check_loop(self, child, 1)?;
                    return self.add(key, &tf, ev, data);
                }
                self.add(key, &tf, ev, data)
            }
            EPOLL_CTL_MOD => {
                if ev & EPOLLEXCLUSIVE != 0 { return Err(EINVAL); }
                let it = self.items.lock().get(&key).cloned().ok_or(ENOENT)?;
                {
                    let mut e = it.ev.lock();
                    if e.0 & EPOLLEXCLUSIVE != 0 { return Err(EINVAL); }
                    *e = (ev | EPOLLERR | EPOLLHUP, data);
                }
                it.queue(&it);
                Ok(())
            }
            EPOLL_CTL_DEL => {
                let it = self.items.lock().remove(&key).ok_or(ENOENT)?;
                self.forget(&it);
                Ok(())
            }
            _ => Err(EINVAL),
        }
    }

    fn add(&self, key: (i32, usize), tf: &FileRef, ev: u32, data: u64) -> Result<()> {
        let mut items = self.items.lock();
        if items.contains_key(&key) { return Err(EEXIST); }
        let it = Arc::new(Item {

            file: Arc::downgrade(tf),
            ev: SpinLockNoIrq::new((ev | EPOLLERR | EPOLLHUP, data)),
            queued: AtomicBool::new(false),
            removed: AtomicBool::new(false),
            socket: tf.fops.socket_id().is_some(),
            token: crate::sync::waitqueue::next_token(),
            queues: tf.fops.poll_queues(tf),
            core: self.core.clone(),
        });
        let me = it.clone();
        let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || me.queue(&me));
        for q in &it.queues {
            match q { PollWait::Static(s) => s.add_callback(it.token, cb.clone()), PollWait::Shared(a) => a.add_callback(it.token, cb.clone()) }
        }
        drop(cb);
        if it.socket { self.sockets.fetch_add(1, Ordering::Relaxed); }
        self.count.fetch_add(1, Ordering::Relaxed);
        items.insert(key, it.clone());
        drop(items);
        self.reserve();
        // Look at it once now: it may be ready already.
        it.queue(&it);
        Ok(())
    }
}

/// ELOOP if adding `child` to `ep` closes a loop or nests too deep.
fn check_loop(ep: &Ep, child: &Arc<Ep>, depth: usize) -> Result<()> {
    if core::ptr::eq(ep, &**child) || depth > MAX_NESTS { return Err(ELOOP); }
    let files: Vec<FileRef> = child.items.lock().values().filter_map(|it| it.file.upgrade()).collect();
    for f in files {
        if let Some(e) = ep_of(&f) { check_loop(ep, &e, depth + 1)?; }
    }
    Ok(())
}

/// The epoll behind `f`, if it is one.
fn ep_of(f: &File) -> Option<Arc<Ep>> {
    if !f.fops.as_any().is_some_and(|a| a.is::<EpollFile>()) { return None; }
    f.private.lock().as_ref().and_then(|b| b.downcast_ref::<Arc<Ep>>()).cloned()
}

/// `f`'s readiness as epoll events, limited to `ev`.
fn revents(f: &File, ev: u32) -> u32 {
    let (r, w, hup) = f.fops.poll(f);
    let mut m = 0;
    if r { m |= EPOLLIN | EPOLLRDNORM; }
    if w { m |= EPOLLOUT | EPOLLWRNORM; }
    if hup { m |= EPOLLHUP | EPOLLRDHUP; }
    m & ev
}

struct EpollFile;

impl FileOps for EpollFile {
    fn poll(&self, f: &File) -> PollState {
        (ep_of(f).is_some_and(|e| e.has_events()), false, false)
    }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> {
        match ep_of(f) { Some(e) => alloc::vec![PollWait::Shared(e.core.wq.clone())], None => Vec::new() }
    }
    fn release(&self, f: &File) {
        if let Some(e) = ep_of(f) { e.shutdown(); }
    }
    fn seekable(&self) -> bool { false }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

// ---------------- system calls ----------------

pub fn sys_epoll_create1(flags: u64) -> SysResult {
    if flags & !(O_CLOEXEC as u64) != 0 { return Err(EINVAL); }
    let f = super::eventfd::new_anon_file("[eventpoll]", O_RDWR, Arc::new(EpollFile), Box::new(Ep::new()));
    install_fd(f, flags & O_CLOEXEC as u64 != 0, 0)
}

pub fn sys_epoll_create(size: u64) -> SysResult {
    if size as i32 <= 0 { return Err(EINVAL); }
    sys_epoll_create1(0)
}

pub fn sys_epoll_ctl(epfd: u64, op: u64, fd: u64, event: u64) -> SysResult {
    let (ev, data) = if op == EPOLL_CTL_DEL { (0, 0) } else {
        let b: [u8; 12] = read_user(event)?;
        (u32::from_ne_bytes(b[..4].try_into().unwrap()), u64::from_ne_bytes(b[4..].try_into().unwrap()))
    };
    let epf = get_file(epfd)?;
    let tf = get_file(fd)?;
    let ep = ep_of(&epf).ok_or(EINVAL)?;
    if Arc::ptr_eq(&epf, &tf) { return Err(EINVAL); }
    // Files that can't be polled (Linux: no ->poll) can't be watched.
    if tf.inode.is_reg() || tf.inode.is_dir() { return Err(EPERM); }
    if ev & EPOLLEXCLUSIVE != 0 && (op != EPOLL_CTL_ADD || ev & !EXCLUSIVE_OK != 0) { return Err(EINVAL); }
    ep.reap();
    ep.ctl(op, fd as i32, tf, ev, data).map(|_| 0)
}

/// epoll_wait/epoll_pwait/epoll_pwait2. `deadline`: monotonic ns (None: forever).
/// `sigmask`: blocked for the wait (a handler for a signal it lets through runs with
/// it still in force; the old mask comes back on return from the handler).
pub fn sys_epoll_pwait(epfd: u64, events: u64, maxevents: u64, deadline: Option<u64>, sigmask: Option<u64>) -> SysResult {
    let max = maxevents as i32;
    if max <= 0 || max as u64 > i32::MAX as u64 / EVENT_SIZE { return Err(EINVAL); }
    check_user(events, max as u64 * EVENT_SIZE, true)?;
    let f = get_file(epfd)?;
    let ep = ep_of(&f).ok_or(EINVAL)?;
    ep.reap();
    if let Some(m) = sigmask { crate::signal::set_temporary_mask(m); }
    let net = ep.sockets.load(Ordering::Relaxed) > 0;
    let mut out = Vec::new();
    let mut dead = false;
    let r = process::wait_interruptible(&[&ep.core.wq], deadline, EINTR, || {
        if net { crate::net::poll(); }
        out = ep.scan(max as usize, &mut dead);
        !out.is_empty()
    });
    if sigmask.is_some() && r.is_ok() { crate::signal::restore_temporary_mask(); }
    if dead { ep.reap(); }
    r?;
    let mut buf = Vec::with_capacity(out.len() * EVENT_SIZE as usize);
    for (e, d) in &out {
        buf.extend_from_slice(&e.to_ne_bytes());
        buf.extend_from_slice(&d.to_ne_bytes());
    }
    copy_to_user(events, &buf)?;
    Ok(out.len() as u64)
}

/// The epoll system calls: `None` for other numbers.
pub fn dispatch(n: u64, a: [u64; 6]) -> Option<SysResult> {
    use crate::syscall::nr;
    let ms_deadline = |t: u64| -> Option<u64> {
        if (t as i32) < 0 { None } else { Some(crate::time::monotonic_ns().saturating_add(t as i32 as u64 * 1_000_000)) }
    };
    let sigmask = |p: u64, size: u64| -> core::result::Result<Option<u64>, i64> {
        if p == 0 { return Ok(None); }
        if size != 8 { return Err(EINVAL); }
        read_user::<u64>(p).map(Some)
    };
    Some(match n {
        nr::EPOLL_CREATE => sys_epoll_create(a[0]),
        nr::EPOLL_CREATE1 => sys_epoll_create1(a[0]),
        nr::EPOLL_CTL => sys_epoll_ctl(a[0], a[1], a[2], a[3]),
        nr::EPOLL_WAIT => sys_epoll_pwait(a[0], a[1], a[2], ms_deadline(a[3]), None),
        nr::EPOLL_PWAIT => sigmask(a[4], a[5]).and_then(|m| sys_epoll_pwait(a[0], a[1], a[2], ms_deadline(a[3]), m)),
        nr::EPOLL_PWAIT2 => {
            let deadline = if a[3] == 0 { None } else {
                match read_user::<[i64; 2]>(a[3]) {
                    Ok([s, ns]) if s >= 0 && (0..1_000_000_000).contains(&ns) =>
                        Some(crate::time::monotonic_ns().saturating_add((s as u64).saturating_mul(1_000_000_000)).saturating_add(ns as u64)),
                    Ok(_) => return Some(Err(EINVAL)),
                    Err(e) => return Some(Err(e)),
                }
            };
            sigmask(a[4], a[5]).and_then(|m| sys_epoll_pwait(a[0], a[1], a[2], deadline, m))
        }
        _ => return None,
    })
}
