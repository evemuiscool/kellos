//! System V semaphores: semget, semop, semtimedop, semctl (Linux's ipc/sem.c).
//!
//! The operations of one semop happen all together or not at all. When they can't yet,
//! the caller queues them on the set and sleeps, and whoever changes the set next does
//! them *for* the sleeper (`SemSet::update`). So a process waiting for zero gets it even
//! if the value is zero only for a moment, and waiters are served in order of arrival.
//!
//! SEM_UNDO: each set keeps, per undo list, what to add to its semaphores when the
//! list's last user exits. A list is a process's (threads share it, CLONE_SYSVSEM; a
//! fork child starts without one; execve keeps it).
use super::*;
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::{copy_to_user, read_user, timespec_ns, user_bytes, SysResult};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicI64, AtomicU64, Ordering};

const GETPID: u32 = 11;
const GETVAL: u32 = 12;
const GETALL: u32 = 13;
const GETNCNT: u32 = 14;
const GETZCNT: u32 = 15;
const SETVAL: u32 = 16;
const SETALL: u32 = 17;
pub const SEM_STAT: u32 = 18;
const SEM_INFO: u32 = 19;
pub const SEM_STAT_ANY: u32 = 20;

const SEM_UNDO: u16 = 0x1000;

/// Limits, Linux's but for SEMMNS (all semaphores together: kernel memory).
const SEMVMX: i32 = 32767;
const SEMMSL: usize = 32000;
const SEMMNI: usize = 32000;
const SEMMNS: usize = 256_000;
const SEMOPM: u64 = 500;

/// struct sembuf.
#[derive(Clone, Copy)]
struct Op { num: u16, op: i16, flags: u16 }

#[derive(Clone, Copy, Default)]
struct Sem { val: i32, pid: i32 }

/// A queued semop. `result` is 1 until somebody finishes it with 0 or an errno.
struct Waiter { ops: Vec<Op>, pid: i32, undo: Option<u64>, result: AtomicI64, wq: WaitQueue }

const WAITING: i64 = 1;

/// What a queued semop waits for: semaphore `num` to become zero, or larger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Blocked { num: u16, zero: bool }

struct SemSet {
    perm: Perm,
    sems: Vec<Sem>,
    otime: u64,
    ctime: u64,
    pending: VecDeque<(Arc<Waiter>, Blocked)>,
    /// By undo list: what its end adds to which semaphores (never 0).
    undo: BTreeMap<u64, BTreeMap<u16, i32>>,
}

impl Object for SemSet { fn perm(&self) -> &Perm { &self.perm } }

static SETS: SpinLockNoIrq<Ids<SemSet>> = SpinLockNoIrq::new(Ids::new());

#[derive(Debug, PartialEq, Eq)]
enum Step { Done, Block(Blocked), Fail(i64) }

/// Waiters finished under the lock, to wake after it.
type Finished = Vec<Arc<Waiter>>;

fn finish(w: Arc<Waiter>, result: i64, out: &mut Finished) {
    w.result.store(result, Ordering::Release);
    out.push(w);
}

fn wake(f: Finished) { for w in f { w.wq.wake_all(); } }

impl SemSet {
    fn new(perm: Perm, n: usize) -> SemSet {
        SemSet { perm, sems: alloc::vec![Sem::default(); n], otime: 0, ctime: now(), pending: VecDeque::new(), undo: BTreeMap::new() }
    }

    /// Add `by` to what undo list `list` does to semaphore `num`; false if out of range.
    fn adjust(&mut self, list: u64, num: u16, by: i32) -> bool {
        let u = self.undo.entry(list).or_default();
        let v = u.get(&num).copied().unwrap_or(0) + by;
        let ok = (-SEMVMX - 1..=SEMVMX).contains(&v);
        if ok { if v == 0 { u.remove(&num); } else { u.insert(num, v); } }
        if u.is_empty() { self.undo.remove(&list); }
        ok
    }

    fn step(&mut self, o: Op, undo: Option<u64>) -> Step {
        let val = self.sems[o.num as usize].val;
        let new = val + o.op as i32;
        if o.op == 0 && val != 0 || new < 0 {
            if o.flags & IPC_NOWAIT != 0 { return Step::Fail(EAGAIN); }
            return Step::Block(Blocked { num: o.num, zero: o.op == 0 });
        }
        if new > SEMVMX { return Step::Fail(ERANGE); }
        if let Some(list) = undo.filter(|_| o.flags & SEM_UNDO != 0) {
            if !self.adjust(list, o.num, -(o.op as i32)) { return Step::Fail(ERANGE); }
        }
        self.sems[o.num as usize].val = new;
        Step::Done
    }

    /// Do all of `ops`, or none.
    fn perform(&mut self, ops: &[Op], pid: i32, undo: Option<u64>) -> Step {
        for (i, &o) in ops.iter().enumerate() {
            let r = self.step(o, undo);
            if r == Step::Done { continue; }
            for b in ops[..i].iter().rev() {
                self.sems[b.num as usize].val -= b.op as i32;
                if let Some(list) = undo.filter(|_| b.flags & SEM_UNDO != 0) { self.adjust(list, b.num, b.op as i32); }
            }
            return r;
        }
        for o in ops { self.sems[o.num as usize].pid = pid; }
        self.otime = now();
        Step::Done
    }

    /// The set changed: do the queued operations that can be done now, oldest first.
    fn update(&mut self, out: &mut Finished) {
        let mut i = 0;
        while i < self.pending.len() {
            let w = self.pending[i].0.clone();
            let result = match self.perform(&w.ops, w.pid, w.undo) {
                Step::Block(b) => { self.pending[i].1 = b; i += 1; continue; }
                Step::Done => 0,
                Step::Fail(e) => e,
            };
            self.pending.remove(i);
            // Its changes may be what an older one waited for.
            if result == 0 && w.ops.iter().any(|o| o.op != 0) { i = 0; }
            finish(w, result, out);
        }
    }

    fn waiting(&self, num: u16, zero: bool) -> u64 {
        self.pending.iter().filter(|(_, b)| *b == Blocked { num, zero }).count() as u64
    }

    /// SETVAL and SETALL: what processes would undo no longer applies.
    fn assign(&mut self, num: u16, val: i32, pid: i32) {
        self.sems[num as usize] = Sem { val, pid };
        self.undo.retain(|_, u| { u.remove(&num); !u.is_empty() });
    }

    fn encode(&self, l: Layout) -> Enc {
        let mut e = Enc::new(l);
        e.perm(&self.perm).time(self.otime);
        if e.wide { e.long(0); }
        e.time(self.ctime);
        if e.wide { e.long(0); }
        e.long(self.sems.len() as u64).long(0).long(0);
        e
    }
}

// ---------------- undo lists ----------------

/// An undo list (`Process::sem_undo`): just its number, the rest is in the sets.
pub struct UndoList(u64);
pub type UndoRef = Arc<UndoList>;

/// The current thread's undo list, made if it has none (SEM_UNDO, clone(CLONE_SYSVSEM)).
pub fn current_undo() -> UndoRef {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    process::with_current(|p| p.sem_undo.get_or_insert_with(|| Arc::new(UndoList(NEXT.fetch_add(1, Ordering::Relaxed)))).clone())
}

/// The current thread exits: if it was the last with its undo list, carry that out.
pub fn exit() {
    let Some(list) = process::with_current(|p| p.sem_undo.take()).and_then(Arc::into_inner) else { return };
    let pid = current_tgid();
    let mut woken = Finished::new();
    let mut t = SETS.lock();
    for s in t.slots.iter_mut().flatten() {
        let Some(u) = s.undo.remove(&list.0) else { continue };
        for (num, by) in u {
            let sem = &mut s.sems[num as usize];
            *sem = Sem { val: (sem.val + by).clamp(0, SEMVMX), pid };
        }
        s.otime = now();
        s.update(&mut woken);
    }
    drop(t);
    wake(woken);
}

// ---------------- the calls ----------------

pub fn sys_semget(key: u64, nsems: u64, flags: u64) -> SysResult {
    let (key, nsems, flags) = (key as i32, nsems as i32, flags as u32);
    if !(0..=SEMMSL as i32).contains(&nsems) { return Err(EINVAL); }
    let n = nsems as usize;
    let c = Caller::get();
    let mut t = SETS.lock();
    if let Some(id) = t.find(key, flags, &c, |s| n <= s.sems.len())? { return Ok(id as u64); }
    if n == 0 { return Err(EINVAL); }
    if t.iter().map(|s| s.sems.len()).sum::<usize>() + n > SEMMNS { return Err(ENOSPC); }
    t.insert(SEMMNI, |id| SemSet::new(Perm::new(id, key, flags, &c), n)).map(|id| id as u64)
}

/// semtimedop with the timeout at `timeout`, a 64-bit timespec (0: none).
pub fn sys_semtimedop(id: u64, ops: u64, nops: u64, timeout: u64) -> SysResult {
    let ns = if timeout != 0 { Some(timespec_ns(read_user(timeout)?)?) } else { None };
    semop(id as i32, ops, nops as u32, ns)
}

pub fn semop(id: i32, ops: u64, nops: u32, timeout_ns: Option<u64>) -> SysResult {
    if nops == 0 || id < 0 { return Err(EINVAL); }
    if nops as u64 > SEMOPM { return Err(E2BIG); }
    let ops: Vec<Op> = user_bytes(ops, nops as u64 * 6)?.chunks_exact(6)
        .map(|b| Op { num: u16::from_le_bytes([b[0], b[1]]), op: i16::from_le_bytes([b[2], b[3]]), flags: u16::from_le_bytes([b[4], b[5]]) }).collect();
    let deadline = timeout_ns.map(|ns| crate::time::monotonic_ns().saturating_add(ns));
    let c = Caller::get();
    let alter = ops.iter().any(|o| o.op != 0);
    // (Held until we return: the list can't end while the operations are queued.)
    let undo = ops.iter().any(|o| o.flags & SEM_UNDO != 0).then(current_undo);
    let undo_id = undo.as_ref().map(|u| u.0);

    let mut woken = Finished::new();
    let mut t = SETS.lock();
    let s = t.get(id)?;
    if ops.iter().any(|o| o.num as usize >= s.sems.len()) { return Err(EFBIG); }
    s.perm.check(&c, if alter { 0o222 } else { 0o444 })?;
    let blocked = match s.perform(&ops, c.pid, undo_id) {
        Step::Done => {
            if alter { s.update(&mut woken); }
            drop(t);
            wake(woken);
            return Ok(0);
        }
        Step::Fail(e) => return Err(e),
        Step::Block(b) => b,
    };
    let w = Arc::new(Waiter { ops, pid: c.pid, undo: undo_id, result: AtomicI64::new(WAITING), wq: WaitQueue::new() });
    s.pending.push_back((w.clone(), blocked));
    drop(t);

    // An interrupted semop is never restarted (signal(7)).
    let r = process::wait_interruptible(&[&w.wq], deadline, EINTR, || w.result.load(Ordering::Acquire) != WAITING);
    if w.result.load(Ordering::Acquire) == WAITING {
        // A signal or the timeout; off the queue, unless somebody finishes it first.
        if let Ok(s) = SETS.lock().get(id) { s.pending.retain(|(p, _)| !Arc::ptr_eq(p, &w)); }
    }
    match w.result.load(Ordering::Acquire) {
        0 => Ok(0),
        WAITING => Err(r.err().unwrap_or(EAGAIN)),
        e => Err(e),
    }
}

/// semctl; `arg` is the union semun as it was passed.
pub fn sys_semctl(id: u64, num: u64, cmd: u64, arg: u64, l: Layout) -> SysResult {
    let (id, num, cmd) = (id as i32, num as i32, cmd as u32);
    if id < 0 { return Err(EINVAL); }
    let c = Caller::get();
    let index = |s: &SemSet| usize::try_from(num).ok().filter(|&n| n < s.sems.len()).ok_or(EINVAL);
    match cmd {
        IPC_INFO | SEM_INFO => {
            let t = SETS.lock();
            let (sets, sems) = if cmd == SEM_INFO { (t.iter().count(), t.iter().map(|s| s.sems.len()).sum()) } else { (20, SEMVMX as usize) };
            let max = t.max_slot();
            drop(t);
            // semmap, semmni, semmns, semmnu, semmsl, semopm, semume, semusz, semvmx, semaem
            let v = [SEMMNS, SEMMNI, SEMMNS, SEMMNS, SEMMSL, SEMOPM as usize, SEMOPM as usize, sets, SEMVMX as usize, sems];
            crate::syscall::write_user(arg, v.map(|v| v as u32))?;
            Ok(max)
        }
        IPC_STAT | SEM_STAT | SEM_STAT_ANY => {
            let mut t = SETS.lock();
            let s = if cmd == IPC_STAT { t.get(id)? } else { t.at(id)? };
            if cmd != SEM_STAT_ANY { s.perm.check(&c, 0o444)?; }
            let (e, id) = (s.encode(l), s.perm.id);
            drop(t);
            e.write(arg)?;
            Ok(if cmd == IPC_STAT { 0 } else { id as u64 })
        }
        IPC_SET => {
            let new = NewPerm::read(arg)?;
            let mut t = SETS.lock();
            let s = t.get(id)?;
            s.perm.check_owner(&c)?;
            s.perm.set(&new);
            s.ctime = now();
            Ok(0)
        }
        IPC_RMID => {
            let mut t = SETS.lock();
            t.get(id)?.perm.check_owner(&c)?;
            let mut gone = t.remove(id).ok_or(EINVAL)?;
            drop(t);
            let mut woken = Finished::new();
            for (w, _) in gone.pending.drain(..) { finish(w, EIDRM, &mut woken); }
            wake(woken);
            Ok(0)
        }
        GETPID | GETVAL | GETNCNT | GETZCNT => {
            let mut t = SETS.lock();
            let s = t.get(id)?;
            s.perm.check(&c, 0o444)?;
            let n = index(s)?;
            Ok(match cmd {
                GETPID => super::shown_pid(s.sems[n].pid) as u64,
                GETVAL => s.sems[n].val as u64,
                _ => s.waiting(n as u16, cmd == GETZCNT),
            })
        }
        GETALL => {
            let mut t = SETS.lock();
            let s = t.get(id)?;
            s.perm.check(&c, 0o444)?;
            let v: Vec<u8> = s.sems.iter().flat_map(|s| (s.val as u16).to_le_bytes()).collect();
            drop(t);
            copy_to_user(arg, &v)?;
            Ok(0)
        }
        SETVAL => {
            let val = arg as i32;
            if !(0..=SEMVMX).contains(&val) { return Err(ERANGE); }
            let mut woken = Finished::new();
            let mut t = SETS.lock();
            let s = t.get(id)?;
            let n = index(s)?;
            s.perm.check(&c, 0o222)?;
            s.assign(n as u16, val, c.pid);
            s.ctime = now();
            s.update(&mut woken);
            drop(t);
            wake(woken);
            Ok(0)
        }
        SETALL => {
            let n = {
                let mut t = SETS.lock();
                let s = t.get(id)?;
                s.perm.check(&c, 0o222)?;
                s.sems.len()
            };
            let v: Vec<i32> = user_bytes(arg, 2 * n as u64)?.chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]]) as i32).collect();
            if v.iter().any(|&v| v > SEMVMX) { return Err(ERANGE); }
            let mut woken = Finished::new();
            let mut t = SETS.lock();
            let s = t.get(id).map_err(|_| EIDRM)?; // removed meanwhile
            for (sem, v) in s.sems.iter_mut().zip(v) { *sem = Sem { val: v, pid: c.pid }; }
            s.undo.clear();
            s.ctime = now();
            s.update(&mut woken);
            drop(t);
            wake(woken);
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// /proc/sysvipc/sem.
pub fn proc_sem() -> Vec<u8> {
    let mut out = String::from("       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n");
    let rows: Vec<_> = SETS.lock().iter().map(|s| (s.perm.clone(), s.sems.len(), s.otime, s.ctime)).collect();
    for (p, n, o, c) in rows {
        out += &format!("{:10} {:10}  {:4o} {:10} {:5} {:5} {:5} {:5} {:10} {:10}\n", p.key, p.id, p.mode, n, p.uid, p.gid, p.cuid, p.cgid, o, c);
    }
    out.into_bytes()
}

/// /proc/sys/kernel/sem.
pub fn proc_limits() -> Vec<u8> { format!("{}\t{}\t{}\t{}\n", SEMMSL, SEMMNS, SEMOPM, SEMMNI).into_bytes() }

#[cfg(test)]
fn test_set(vals: &[i32]) -> SemSet {
    let mut s = SemSet::new(Perm { id: 0, key: 0, uid: 0, gid: 0, cuid: 0, cgid: 0, mode: 0 }, vals.len());
    for (s, &val) in s.sems.iter_mut().zip(vals) { s.val = val; }
    s
}
#[cfg(test)]
fn op(num: u16, op: i16, flags: u16) -> Op { Op { num, op, flags } }

#[test_case]
fn operations_are_all_or_nothing() {
    let mut s = test_set(&[2, 0]);
    let ops = [op(0, -1, SEM_UNDO), op(1, 3, SEM_UNDO), op(0, -2, 0)];
    assert_eq!(s.perform(&ops, 9, Some(1)), Step::Block(Blocked { num: 0, zero: false }));
    assert!(s.sems[0].val == 2 && s.sems[1].val == 0 && s.sems[0].pid == 0 && s.undo.is_empty());
    assert_eq!(s.perform(&ops[..2], 9, Some(1)), Step::Done);
    assert!(s.sems[0].val == 1 && s.sems[1].val == 3 && s.sems[1].pid == 9);
    assert_eq!((s.undo[&1][&0], s.undo[&1][&1]), (1, -3));
    assert_eq!(s.perform(&[op(1, i16::MAX, 0)], 9, None), Step::Fail(ERANGE));
    assert_eq!(s.perform(&[op(1, 0, IPC_NOWAIT)], 9, None), Step::Fail(EAGAIN));
}

#[test_case]
fn a_momentary_zero_is_not_missed() {
    let mut s = test_set(&[1]);
    let waiter = |ops: Vec<Op>| Arc::new(Waiter { ops, pid: 1, undo: None, result: AtomicI64::new(WAITING), wq: WaitQueue::new() });
    let (zero, take) = (waiter(alloc::vec![op(0, 0, 0)]), waiter(alloc::vec![op(0, -2, 0)]));
    s.pending.push_back((zero.clone(), Blocked { num: 0, zero: true }));
    s.pending.push_back((take.clone(), Blocked { num: 0, zero: false }));
    let mut out = Finished::new();
    s.update(&mut out);
    assert!(out.is_empty() && s.waiting(0, true) == 1 && s.waiting(0, false) == 1);
    // +1 lets `take` run, which makes it zero, which is what the older one waits for.
    s.sems[0].val = 2;
    s.update(&mut out);
    assert!(out.len() == 2 && s.pending.is_empty() && zero.result.load(Ordering::Relaxed) == 0);
}
