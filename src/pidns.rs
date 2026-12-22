//! PID namespaces: each numbers the processes in it from 1, and those in it see no
//! others (Linux's pid_namespaces(7)).
//!
//! The process table, and everything else in the kernel, uses *kernel* ids: those of the
//! initial namespace. A process also has a number in its own namespace and in every one
//! between that and the initial one. Ids are translated where they cross to user space:
//! `arg` for ids a program passes in, `shown` for ids it sees (0 if not in its
//! namespace). `None` as a namespace (`Ns`) is the initial one, where every id is itself.
//!
//! The first process in a namespace is its init: orphans become its children, signals it
//! has no handler for don't reach it from inside, and when it ends so does everything in
//! the namespace, for good.
//!
//! Locks: `PidNs::ids` is a leaf, taken under SCHED or alone.
use crate::process::{self, Pid};
use crate::sync::SpinLock;
use crate::syscall::errno::ENOSPC;
use crate::userns;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub type Ns = Option<Arc<PidNs>>;

/// Inode number of the initial namespace (/proc/<pid>/ns, Linux's).
pub const INIT_INO: u64 = 0xEFFF_FFFC;
const MAX_LEVEL: u32 = 32;
/// Numbers of dead processes are dropped when a namespace has given out this many more.
const PRUNE_EVERY: u64 = 1024;

#[derive(Default)]
struct Ids { last: u64, kernel: BTreeMap<u64, Pid>, own: BTreeMap<Pid, u64> }

pub struct PidNs {
    pub parent: Ns,
    level: u32,
    pub ino: u64,
    /// The user namespace whose capabilities count here.
    pub owner: userns::Ns,
    ids: SpinLock<Ids>,
    /// Kernel id of its init (0: nobody has been in it yet).
    init: AtomicU64,
    /// Its init has ended. Set under SCHED.
    dead: AtomicBool,
}

impl PidNs {
    pub fn is_init(&self, tgid: Pid) -> bool { self.init.load(Ordering::Relaxed) == tgid }
    pub fn init(&self) -> Pid { self.init.load(Ordering::Relaxed) }
    pub fn is_dead(&self) -> bool { self.dead.load(Ordering::Relaxed) }
    pub fn set_dead(&self) { self.dead.store(true, Ordering::Relaxed); }
}

fn level(ns: &Ns) -> u32 { ns.as_ref().map_or(0, |n| n.level) }
pub fn ino(ns: &Ns) -> u64 { ns.as_ref().map_or(INIT_INO, |n| n.ino) }
pub fn same(a: &Ns, b: &Ns) -> bool { ino(a) == ino(b) }

/// Is `ns` the namespace `top`, or somewhere below it?
pub fn is_within(ns: &Ns, top: &Ns) -> bool {
    let mut ns = ns.clone();
    while level(&ns) > level(top) { ns = ns.and_then(|n| n.parent.clone()); }
    same(&ns, top)
}

/// A new namespace below `parent`, empty.
pub fn create(parent: &Ns, owner: userns::Ns) -> Result<Arc<PidNs>, i64> {
    if level(parent) >= MAX_LEVEL { return Err(ENOSPC); }
    Ok(Arc::new(PidNs {
        parent: parent.clone(), level: level(parent) + 1, ino: userns::new_ino(), owner,
        ids: SpinLock::new(Ids::default()), init: AtomicU64::new(0), dead: AtomicBool::new(false),
    }))
}

/// Number the new task `pid` in `ns` and the namespaces above it. The first one is init.
pub fn enter(ns: &Ns, pid: Pid) {
    let mut at = ns.clone();
    while let Some(n) = at {
        let mut i = n.ids.lock();
        i.last += 1;
        let nr = i.last;
        i.kernel.insert(nr, pid);
        i.own.insert(pid, nr);
        drop(i);
        let _ = n.init.compare_exchange(0, pid, Ordering::Relaxed, Ordering::Relaxed);
        at = n.parent.clone();
    }
}

/// Forget the numbers of tasks that are gone, now and then. `live`: every id in use, also
/// as a process group or session.
pub fn prune(ns: &Ns, live: impl Fn() -> BTreeSet<Pid>) {
    let mut at = ns.clone();
    while let Some(n) = at {
        let mut i = n.ids.lock();
        if i.last % PRUNE_EVERY == 0 {
            let live = live();
            i.kernel.retain(|_, p| live.contains(p));
            i.own.retain(|p, _| live.contains(p));
        }
        drop(i);
        at = n.parent.clone();
    }
}

/// What `pid` is called in `ns`; 0 if it isn't in there.
pub fn shown_in(ns: &Ns, pid: Pid) -> Pid {
    match ns { None => pid, Some(n) => n.ids.lock().own.get(&pid).copied().unwrap_or(0) }
}

/// The kernel id of what `ns` calls `nr`.
pub fn lookup(ns: &Ns, nr: u64) -> Option<Pid> {
    match ns { None => Some(nr), Some(n) => n.ids.lock().kernel.get(&nr).copied() }
}

/// The current process's namespace (the initial one before there are processes).
pub fn current() -> Ns { process::try_with_current(|p| p.pid_ns.clone()).flatten() }
/// `pid` as the current process sees it.
pub fn shown(pid: Pid) -> Pid { shown_in(&current(), pid) }
/// An id argument of the current process, if there is such a process (always, in the
/// initial namespace: the process table knows).
pub fn arg(nr: u64) -> Option<Pid> { lookup(&current(), nr) }
/// The same, 0 being the calling thread.
pub fn arg_or_me(nr: u64) -> Option<Pid> { if nr == 0 { Some(process::current_pid()) } else { arg(nr) } }
/// A system call's result that is an id.
pub fn shown_ok(r: Result<Pid, i64>) -> Result<Pid, i64> { r.map(shown) }
/// What gettid returns.
pub fn my_tid() -> Pid { let (ns, pid) = process::with_current(|p| (p.pid_ns.clone(), p.pid)); shown_in(&ns, pid) }

#[test_case]
fn numbers_in_nested_namespaces() {
    let a = Some(create(&None, None).unwrap());
    let b = Some(create(&a, None).unwrap());
    enter(&a, 100);
    enter(&b, 101);
    enter(&a, 102);
    let see = |ns: &Ns| [100, 101, 102].map(|p| shown_in(ns, p));
    assert_eq!((see(&None), see(&a), see(&b)), ([100, 101, 102], [1, 2, 3], [0, 1, 0]));
    assert_eq!((lookup(&a, 2), lookup(&b, 1), lookup(&b, 2), lookup(&None, 7)), (Some(101), Some(101), None, Some(7)));
    assert!(a.as_ref().unwrap().is_init(100) && b.as_ref().unwrap().is_init(101));
    assert!(is_within(&b, &a) && is_within(&b, &None) && is_within(&a, &a) && !is_within(&a, &b));
}

#[test_case]
fn numbers_of_the_dead_are_dropped() {
    let a = Some(create(&None, None).unwrap());
    for p in 0..PRUNE_EVERY { enter(&a, 5000 + p); }
    prune(&a, || [5000, 5009].into());
    assert_eq!((shown_in(&a, 5000), shown_in(&a, 5009), shown_in(&a, 5001), lookup(&a, 2)), (1, 10, 0, None));
    enter(&a, 9000);
    assert_eq!(shown_in(&a, 9000), PRUNE_EVERY + 1);
}
