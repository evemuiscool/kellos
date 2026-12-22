//! POSIX per-process timers: timer_create and friends (Linux's kernel/time/posix-timers.c).
//!
//! A timer belongs to its process (`SigGroup::timers`), and expiring sends a signal to
//! the process or (SIGEV_THREAD_ID) to one thread. C libraries make SIGEV_THREAD of
//! that: a thread in sigwaitinfo. The kernel timer behind them is the alarms' one
//! (`signal::fire_alarms`), armed for the earliest expiry of all.
//!
//! As on Linux each timer has at most one signal queued, and a periodic one is armed
//! again only when that is taken (`dequeued`), counting the periods missed as its
//! overrun: an interval of 1 ns can't keep the CPU in the timer softirq. Pending signals
//! are a bit mask here, so timers sharing a signal keep its bit set until each has been
//! taken; the siginfo (SI_TIMER, id, overrun, value) comes from the timer.
//!
//! Not here: the CPU-time clocks (ENOTSUP).
use crate::process::{self, Pid};
use crate::signal::{SigGroup, SIGALRM};
use crate::syscall::errno::*;
use crate::syscall::{read_user, timespec_ns, write_user, SysResult};
use crate::time::{monotonic_ns, realtime_ns};

const SIGEV_SIGNAL: u32 = 0;
const SIGEV_NONE: u32 = 1;
const SIGEV_THREAD: u32 = 2;
const SIGEV_THREAD_ID: u32 = 4;
const TIMER_ABSTIME: u64 = 1;
/// The most timers one process may have (Linux: RLIMIT_SIGPENDING).
const MAX_TIMERS: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Notify { Nobody, Process, Thread(Pid) }

pub struct PosixTimer {
    id: i32,
    realtime: bool,
    pub notify: Notify,
    pub signo: u8,
    value: u64,
    /// Next expiry, monotonic ns (0: disarmed), and the period (0: one-shot).
    next: u64,
    interval: u64,
    /// Periodic and past `next`: waits, unarmed, for its signal to be taken.
    expired: bool,
    /// Its signal is pending.
    pub queued: bool,
    /// Periods missed before the last signal taken.
    overrun: i32,
}

/// What a timer's signal says in its siginfo.
#[derive(Clone, Copy, Debug)]
pub struct TimerInfo { pub id: i32, pub overrun: i32, pub value: u64 }

impl PosixTimer {
    /// The expiry the kernel timer must be armed for.
    pub fn due(&self) -> Option<u64> {
        (self.next != 0 && !self.expired && self.notify != Notify::Nobody).then_some(self.next)
    }

    /// It expired. Returns whether to send its signal (not while one is still queued).
    pub fn expire(&mut self) -> bool {
        if self.interval > 0 { self.expired = true; } else { self.next = 0; }
        !core::mem::replace(&mut self.queued, true)
    }

    /// An expired periodic timer goes on from its first period after now: returns the
    /// expiry to arm for. `overrun` becomes the periods missed.
    fn forward(&mut self) -> Option<u64> {
        self.overrun = 0;
        if !core::mem::take(&mut self.expired) { return None; }
        let from = crate::signal::rearm_from(monotonic_ns(), self.interval);
        let missed = from.saturating_sub(self.next) / self.interval;
        self.overrun = missed.min(i32::MAX as u64) as i32;
        self.next = self.next.saturating_add((missed + 1).saturating_mul(self.interval));
        Some(self.next)
    }

    /// Time to the next expiry in ns; 0 when disarmed.
    fn left(&self, now: u64) -> u64 {
        match self.next {
            0 => 0,
            at if at > now => at - now,
            at if self.interval > 0 => self.interval - (now - at) % self.interval,
            _ if self.notify == Notify::Nobody => 0,
            _ => 1, // expiring right now
        }
    }
}

/// `sig` was taken from `target`'s pending set: the timer that sent it, if one did, the
/// expiry to arm the kernel timer for, and whether another timer's `sig` waits there too.
pub fn dequeued(g: &mut SigGroup, sig: u8, target: Notify) -> (Option<TimerInfo>, Option<u64>, bool) {
    let mut of_sig = g.timers.iter_mut().filter(|t| t.queued && t.signo == sig && t.notify == target);
    let Some(t) = of_sig.next() else { return (None, None, false) };
    t.queued = false;
    let rearm = t.forward();
    (Some(TimerInfo { id: t.id, overrun: t.overrun, value: t.value }), rearm, of_sig.next().is_some())
}

/// `sig`'s action changed. Ignored now: what timers had queued is gone. Not ignored any
/// more: periodic timers whose signal was dropped go on. Returns the expiry to arm for.
pub fn action_changed(g: &mut SigGroup, sig: u8, ignored: bool) -> Option<u64> {
    let of_sig = g.timers.iter_mut().filter(|t| t.signo == sig);
    if ignored { of_sig.for_each(|t| t.queued = false); return None; }
    of_sig.filter(|t| t.expired && !t.queued).filter_map(|t| t.forward()).min()
}

/// Run `f` on the current process's timer `id`.
fn with_timer<R>(id: u64, f: impl FnOnce(&mut PosixTimer) -> R) -> Result<R, i64> {
    process::with_current(|p| {
        let mut g = p.sig.group.lock();
        g.timers.iter_mut().find(|t| t.id == id as i32).map(f)
    }).ok_or(EINVAL)
}

/// timer_create(clock, sigevent, timer_t *). A null sigevent: SIGALRM with the id.
pub fn sys_timer_create(clock: u64, event: u64, idp: u64) -> SysResult {
    let realtime = match clock as u32 {
        0 | 8 | 11 => true,  // CLOCK_REALTIME, _ALARM, TAI
        1 | 7 | 9 => false,  // CLOCK_MONOTONIC, BOOTTIME, _ALARM
        2..=6 => return Err(EOPNOTSUPP), // CPU time, _RAW, _COARSE
        _ => return Err(EINVAL),
    };
    let (mut value, mut signo, mut kind, mut tid) = (0u64, SIGALRM as u32, SIGEV_SIGNAL, 0u32);
    if event != 0 {
        value = read_user(event)?;
        [signo, kind, tid] = read_user(event + 8)?;
    }
    if !matches!(kind, SIGEV_SIGNAL | SIGEV_NONE | SIGEV_THREAD | SIGEV_THREAD_ID) { return Err(EINVAL); }
    if kind == SIGEV_NONE { signo = 0; } else if !(1..=64).contains(&signo) { return Err(EINVAL); }
    let id = process::with_sched(|s| {
        let me = &s.procs[&process::current_pid()];
        let notify = match kind {
            SIGEV_NONE => Notify::Nobody,
            SIGEV_THREAD_ID => match crate::pidns::lookup(&me.pid_ns, tid as u64).and_then(|t| s.procs.get(&t)) {
                Some(t) if t.tgid == me.tgid && !t.is_dead() => Notify::Thread(t.pid),
                _ => return Err(EINVAL),
            },
            _ => Notify::Process,
        };
        let mut g = me.sig.group.lock();
        if g.timers.len() >= MAX_TIMERS { return Err(EAGAIN); }
        let mut id = g.next_timer;
        while g.timers.iter().any(|t| t.id == id) { id = id.checked_add(1).unwrap_or(0); }
        g.next_timer = id.checked_add(1).unwrap_or(0);
        if event == 0 { value = id as u64; }
        g.timers.push(PosixTimer {
            id, realtime, notify, signo: signo as u8, value, next: 0, interval: 0, expired: false, queued: false, overrun: 0,
        });
        Ok(id)
    })?;
    if let Err(e) = write_user(idp, id) {
        let _ = sys_timer_delete(id as u64);
        return Err(e);
    }
    Ok(0)
}

/// struct itimerspec: it_interval, it_value.
fn itimerspec(interval: u64, left: u64) -> [u64; 4] {
    const S: u64 = 1_000_000_000;
    [interval / S, interval % S, left / S, left % S]
}

pub fn sys_timer_settime(id: u64, flags: u64, new: u64, old: u64) -> SysResult {
    if new == 0 { return Err(EINVAL); }
    let [is, ins, vs, vns]: [u64; 4] = read_user(new)?;
    let (interval, value) = (timespec_ns([is, ins])?, timespec_ns([vs, vns])?);
    let now = monotonic_ns();
    let (was, arm) = with_timer(id, |t| {
        let was = itimerspec(t.interval, t.left(now));
        t.next = if value == 0 { 0 } else if flags & TIMER_ABSTIME == 0 {
            now.saturating_add(value)
        } else if t.realtime {
            value.saturating_sub(realtime_ns().saturating_sub(now)).max(1)
        } else { value };
        t.interval = if value == 0 { 0 } else { interval };
        t.expired = false;
        t.overrun = 0;
        (was, t.due())
    })?;
    if let Some(at) = arm { crate::signal::arm_alarm(at); }
    if old != 0 { write_user(old, was)?; }
    Ok(0)
}

pub fn sys_timer_gettime(id: u64, cur: u64) -> SysResult {
    let now = monotonic_ns();
    let v = with_timer(id, |t| itimerspec(t.interval, t.left(now)))?;
    write_user(cur, v)?;
    Ok(0)
}

pub fn sys_timer_getoverrun(id: u64) -> SysResult { with_timer(id, |t| t.overrun as u64) }

pub fn sys_timer_delete(id: u64) -> SysResult {
    process::with_current(|p| {
        let mut g = p.sig.group.lock();
        let i = g.timers.iter().position(|t| t.id == id as i32).ok_or(EINVAL)?;
        g.timers.swap_remove(i);
        Ok(0)
    })
}
