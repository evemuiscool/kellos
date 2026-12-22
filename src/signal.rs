//! POSIX signals, Linux x86_64 ABI: `rt_sigaction` handlers run in user mode on a
//! Linux-layout `rt_sigframe`, and `rt_sigreturn` restores the interrupted state.
//!
//! Signals are acted on when a system call returns (`deliver`; blocking calls are
//! interrupted with EINTR) and when an interrupt that arrived in user mode does
//! (`deliver_irq`), so a program busy without system calls gets its handlers run too:
//! a signal for a thread running on another CPU sends that CPU an interrupt. Both have
//! the user's complete registers, in a `SyscallFrame`.
use crate::gdt::{USER_CS, USER_CS32, USER_DS};
use crate::posix_timers::{self, Notify, PosixTimer, TimerInfo};
use crate::process::{self, Process};
use crate::syscall::errno::*;
use crate::syscall::{self, SyscallFrame};

pub const SIGHUP: u8 = 1;
pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
pub const SIGPIPE: u8 = 13;
pub const SIGALRM: u8 = 14;
pub const SIGCHLD: u8 = 17;
pub const SIGCONT: u8 = 18;
pub const SIGSTOP: u8 = 19;
pub const SIGTSTP: u8 = 20;
pub const SIGTTIN: u8 = 21;
pub const SIGTTOU: u8 = 22;
pub const SIGURG: u8 = 23;
pub const SIGWINCH: u8 = 28;
pub const SIGSYS: u8 = 31;

pub const SIG_DFL: u64 = 0;
pub const SIG_IGN: u64 = 1;
const SA_RESTART: u64 = 0x1000_0000;
const SA_ONSTACK: u64 = 0x0800_0000;
const SA_NODEFER: u64 = 0x4000_0000;
const SA_RESETHAND: u64 = 0x8000_0000;
pub const SA_RESTORER: u64 = 0x0400_0000;

pub fn bit(sig: u8) -> u64 { 1u64 << (sig - 1) }
/// SIGKILL and SIGSTOP can't be caught, blocked or ignored.
pub const UNBLOCKABLE: u64 = (1 << (SIGKILL - 1)) | (1 << (SIGSTOP - 1));

/// Signals whose default action is to do nothing (SIGCONT's "continue" happens when
/// it is sent, see `post`).
pub fn default_ignores(sig: u8) -> bool {
    matches!(sig, SIGCHLD | SIGCONT | SIGURG | SIGWINCH)
}

/// Signals whose default action is to stop the process (job control).
pub fn is_stop(sig: u8) -> bool { matches!(sig, SIGSTOP | SIGTSTP | SIGTTIN | SIGTTOU) }
const STOP_MASK: u64 = (1 << (SIGSTOP - 1)) | (1 << (SIGTSTP - 1)) | (1 << (SIGTTIN - 1)) | (1 << (SIGTTOU - 1));

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SigAction { pub handler: u64, pub flags: u64, pub restorer: u64, pub mask: u64 }

/// Signal state shared by every thread of a thread group (Linux's `sighand_struct` and
/// `signal_struct`): dispositions, process-directed pending signals, job control and the
/// alarm. Lock order: a leaf taken under `process::SCHED` (never the other way round).
pub struct SigGroup {
    pub actions: [SigAction; 64],
    /// Signals sent to the process (kill): any thread that doesn't block one takes it.
    pub pending: u64,
    /// ITIMER_REAL: (expiry, reload interval) in monotonic ns.
    pub alarm: Option<(u64, u64)>,
    /// A periodic alarm expired and waits, unarmed, for its SIGALRM to be dequeued
    /// (alarm_dequeued), like Linux's dequeue_signal: re-arming from the timer softirq
    /// let a 1 µs interval refire forever and starve the CPU.
    pub alarm_wait: bool,
    /// timer_create's timers, and the id to try for the next one.
    pub timers: alloc::vec::Vec<PosixTimer>,
    pub next_timer: i32,
    /// Job control: stopped by a stop signal (every thread parks until SIGCONT / SIGKILL).
    pub stopped: bool,
    /// For the parent's wait4: stopped by this signal (WUNTRACED) / continued (WCONTINUED),
    /// not yet reported.
    pub stop_report: Option<u8>,
    pub cont_report: bool,
    /// The group is exiting (exit_group, a fatal signal) with this wait status.
    pub group_exit: Option<i32>,
    /// Woken whenever a signal is queued for the group or one of its threads: signalfd
    /// readers and pollers wait here.
    pub sfd_wq: alloc::sync::Arc<crate::sync::WaitQueue>,
}

pub type SigGroupRef = alloc::sync::Arc<crate::sync::SpinLock<SigGroup>>;

impl SigGroup {
    fn new(actions: [SigAction; 64]) -> SigGroupRef {
        alloc::sync::Arc::new(crate::sync::SpinLock::new(SigGroup {
            actions, pending: 0, alarm: None, alarm_wait: false, timers: alloc::vec::Vec::new(), next_timer: 0, stopped: false, stop_report: None, cont_report: false, group_exit: None,
            sfd_wq: crate::sync::WaitQueue::new_arc(),
        }))
    }
}

/// One thread's signal state; `group` is shared with the other threads.
pub struct SigState {
    /// Signals sent to this thread (tgkill, faults, SIGPIPE).
    pub pending: u64,
    pub blocked: u64,
    /// The mask to restore after a handler interrupts `rt_sigsuspend`.
    pub saved_mask: Option<u64>,
    /// sigaltstack: where SA_ONSTACK handlers run.
    pub alt: AltStack,
    pub group: SigGroupRef,
    /// Told to exit: the group is exiting, or another thread is in execve.
    pub zap: bool,
    /// Parked for a group stop.
    pub parked: bool,
}

impl SigState {
    pub fn new() -> SigState { Self::with_actions([SigAction::default(); 64]) }
    pub fn ignore_all() -> SigState {
        let mut a = [SigAction::default(); 64];
        for x in a.iter_mut() { x.handler = SIG_IGN; }
        Self::with_actions(a)
    }
    fn with_actions(actions: [SigAction; 64]) -> SigState {
        SigState { pending: 0, blocked: 0, saved_mask: None, alt: AltStack::NONE, group: SigGroup::new(actions), zap: false, parked: false }
    }
    /// A new thread of the same group (clone with CLONE_THREAD): same mask, nothing pending.
    pub fn new_thread(&self) -> SigState {
        SigState { pending: 0, blocked: self.blocked, saved_mask: None, alt: AltStack::NONE, group: self.group.clone(), zap: false, parked: false }
    }
    /// A new process (fork): same dispositions and mask, nothing pending, no alarm.
    pub fn fork(&self) -> SigState {
        let actions = self.group.lock().actions;
        SigState { pending: 0, blocked: self.blocked, saved_mask: None, alt: self.alt, group: SigGroup::new(actions), zap: false, parked: false }
    }
    /// Signals this thread could take now (its own and the process's, unblocked).
    pub fn deliverable(&self) -> u64 {
        (self.pending | self.group.lock().pending) & !(self.blocked & !UNBLOCKABLE)
    }
    /// Does this thread have something to act on: a signal, an exit order, a group stop?
    pub fn action_needed(&self) -> bool {
        if self.zap { return true; }
        let g = self.group.lock();
        ((self.pending | g.pending) & !(self.blocked & !UNBLOCKABLE)) != 0 || (g.stopped && !self.parked)
    }
    pub fn action(&self, sig: u8) -> SigAction { self.group.lock().actions[sig as usize - 1] }
    /// Is this thread going to die: SIGKILL pending, or told to exit (Linux's
    /// fatal_signal_pending)? Long kernel loops check it so a killed task stops.
    pub fn fatal_pending(&self) -> bool {
        if self.zap { return true; }
        let g = self.group.lock();
        (self.pending | g.pending) & bit(SIGKILL) != 0 || g.group_exit.is_some()
    }

    /// What execve keeps: ignored signals stay ignored, handlers go back to default,
    /// timer_create's timers are gone.
    pub fn exec_reset(&mut self) {
        let mut g = self.group.lock();
        for a in g.actions.iter_mut() {
            if a.handler != SIG_IGN { *a = SigAction::default(); }
        }
        g.timers.clear();
        drop(g);
        self.saved_mask = None;
        self.alt = AltStack::NONE;
    }
}

// ---------------- alternate stacks ----------------

pub const SS_ONSTACK: u32 = 1;
pub const SS_DISABLE: u32 = 2;
/// Forget the alternate stack while a handler is on it (sigreturn brings it back), so
/// that the handler may switch away from it.
pub const SS_AUTODISARM: u32 = 1 << 31;
const MINSIGSTKSZ: u64 = 2048;

/// A thread's alternate signal stack; none if `size` is 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AltStack { pub sp: u64, pub flags: u32, pub size: u64 }

impl AltStack {
    pub const NONE: AltStack = AltStack { sp: 0, flags: SS_DISABLE, size: 0 };
    /// Is a program with stack pointer `sp` running on it?
    fn on(&self, sp: u64) -> bool {
        self.flags & SS_AUTODISARM == 0 && sp > self.sp && sp - self.sp <= self.size
    }
}

/// sigaltstack: the current one as user space sees it (`sp` is the caller's stack
/// pointer), and set a new one.
pub fn sigaltstack(new: Option<AltStack>, sp: u64) -> Result<AltStack, i64> {
    process::with_current(|p| {
        let cur = p.sig.alt;
        let state = if cur.size == 0 { SS_DISABLE } else if cur.on(sp) { SS_ONSTACK } else { 0 };
        let old = AltStack { flags: state | cur.flags & SS_AUTODISARM, ..cur };
        if let Some(n) = new {
            if cur.on(sp) { return Err(EPERM); }
            p.sig.alt = match n.flags & !SS_AUTODISARM {
                SS_DISABLE => AltStack::NONE,
                0 | SS_ONSTACK if n.size < MINSIGSTKSZ => return Err(ENOMEM),
                0 | SS_ONSTACK => n,
                _ => return Err(EINVAL),
            };
        }
        Ok(old)
    })
}

pub fn sys_sigaltstack(new: u64, old: u64, sp: u64) -> Result<u64, i64> {
    let n = if new == 0 { None } else {
        let [sp, flags, size] = syscall::read_user::<[u64; 3]>(new)?;
        Some(AltStack { sp, flags: flags as u32, size })
    };
    let o = sigaltstack(n, sp)?;
    if old != 0 { syscall::write_user(old, [o.sp, o.flags as u64, o.size])?; }
    Ok(0)
}

/// Where the frame for a handler with `flags` goes, for a program at stack pointer `sp`.
pub struct FrameStack {
    /// The frame goes below this ...
    pub top: u64,
    /// ... but not below this: the end of the alternate stack.
    pub limit: u64,
    /// What sigreturn restores.
    pub alt: AltStack,
}

pub fn frame_stack(flags: u64, sp: u64, red_zone: u64) -> FrameStack {
    process::with_current(|p| {
        let alt = p.sig.alt;
        let on = alt.on(sp);
        let enter = flags & SA_ONSTACK != 0 && alt.size != 0 && !on;
        if alt.flags & SS_AUTODISARM != 0 { p.sig.alt = AltStack::NONE; }
        FrameStack {
            top: if enter { alt.sp.wrapping_add(alt.size) } else { sp.wrapping_sub(red_zone) },
            limit: if enter || on { alt.sp } else { 0 },
            alt,
        }
    })
}

/// Make `sig` pending for `p`'s whole process, or (`thread`) for `p` alone, unless it
/// would be ignored (a blocked signal never is, like on Linux: sigwait or a signalfd may
/// want it). Returns whether it was queued.
pub fn post(p: &mut Process, sig: u8, thread: bool) -> bool {
    if sig == 0 || sig > 64 { return false; }
    let grp = p.sig.group.clone();
    let mut g = grp.lock();
    // Job control side effects happen at send time, whatever the disposition.
    if sig == SIGCONT {
        g.pending &= !STOP_MASK;
        p.sig.pending &= !STOP_MASK;
        if g.stopped {
            g.stopped = false;
            g.stop_report = None;
            g.cont_report = true;
        }
    } else if is_stop(sig) {
        g.pending &= !bit(SIGCONT);
        p.sig.pending &= !bit(SIGCONT);
    }
    let a = g.actions[sig as usize - 1];
    let blocked = p.sig.blocked & bit(sig) != 0;
    if sig != SIGKILL && !blocked && (a.handler == SIG_IGN || (a.handler == SIG_DFL && (default_ignores(sig) || spared(p, sig)))) { return false; }
    if thread { p.sig.pending |= bit(sig); } else { g.pending |= bit(sig); }
    true
}

/// The init of a PID namespace only gets the signals it handles, or its namespace would
/// be easy to end by accident; SIGKILL and SIGSTOP work from outside (see `sys_kill`).
fn spares_init(sig: u8) -> bool { sig != SIGKILL && sig != SIGSTOP }
fn spared(p: &Process, sig: u8) -> bool { spares_init(sig) && p.is_ns_init() }

/// A signal taken from a pending set: what its siginfo says if a timer sent it, and the
/// expiry to arm the alarm timer for (`arm_alarm`, with no locks held).
struct Taken { sig: u8, timer: Option<TimerInfo>, rearm: Option<u64> }

/// Take `sig`, pending for the thread itself (`own`) or its process.
fn take_pending(p: &mut SigState, g: &mut SigGroup, sig: u8, own: bool) -> Taken {
    let target = if own { Notify::Thread(process::current_pid()) } else { Notify::Process };
    let (timer, mut rearm, more) = posix_timers::dequeued(g, sig, target);
    if !more { if own { p.pending &= !bit(sig); } else { g.pending &= !bit(sig); } }
    if sig == SIGALRM && timer.is_none() { rearm = alarm_dequeued(g); }
    Taken { sig, timer, rearm }
}

/// Take one pending signal in `mask` from the current thread, its own first, then its
/// process's, whatever its action (signalfd, sigtimedwait).
pub fn take_in(mask: u64) -> Option<(u8, Option<TimerInfo>)> {
    let t = process::with_current(|p| {
        let grp = p.sig.group.clone();
        let mut g = grp.lock();
        let own = p.sig.pending & mask != 0;
        let d = if own { p.sig.pending & mask } else { g.pending & mask };
        if d == 0 { return None; }
        Some(take_pending(&mut p.sig, &mut g, d.trailing_zeros() as u8 + 1, own))
    })?;
    if let Some(at) = t.rearm { arm_alarm(at); }
    Some((t.sig, t.timer))
}

/// siginfo_t: SI_USER without details, or SI_TIMER.
fn siginfo(sig: u8, timer: Option<TimerInfo>) -> [u64; 16] {
    let mut i = [0u64; 16];
    i[0] = sig as u64; // si_signo, si_errno
    if let Some(t) = timer {
        i[1] = SI_TIMER as u32 as u64; // si_code
        i[2] = t.id as u32 as u64 | (t.overrun as u32 as u64) << 32; // si_timerid, si_overrun
        i[3] = t.value; // si_value
    }
    i
}
pub const SI_TIMER: i32 = -2;

enum Next { Nothing, Kill(u8), Stop(u8), Park, Zap, Handler(u8, SigAction, Option<TimerInfo>) }

/// Take the next deliverable signal: default actions are resolved here (ignored ones
/// are dropped), a handled one is returned (and removed from pending only if `take`).
/// With `keep_fatal` one that kills the process stays pending too, for `deliver`.
/// Thread-directed signals come first, like Linux.
fn next_signal(take: bool, keep_fatal: bool) -> Next {
    let mut rearm: Option<u64> = None;
    let next = process::with_sched(|s| {
        let cur = process::current_pid();
        let p = s.procs.get_mut(&cur).unwrap();
        if !p.is_user() { return Next::Nothing; }
        if p.sig.zap { return Next::Zap; }
        let ns_init = p.is_ns_init();
        let grp = p.sig.group.clone();
        let mut g = grp.lock();
        if g.stopped && !p.sig.parked && (p.sig.pending | g.pending) & bit(SIGKILL) == 0 { return Next::Park; }
        loop {
            let mask = !(p.sig.blocked & !UNBLOCKABLE);
            let (d, own) = match p.sig.pending & mask {
                0 => (g.pending & mask, false),
                d => (d, true),
            };
            if d == 0 { return Next::Nothing; }
            let sig = d.trailing_zeros() as u8 + 1;
            let a = g.actions[sig as usize - 1];
            let handled = sig != SIGKILL && a.handler != SIG_DFL && a.handler != SIG_IGN;
            if handled && !take { return Next::Handler(sig, a, None); }
            let spared = a.handler == SIG_DFL && ns_init && spares_init(sig);
            let fatal = sig == SIGKILL || (a.handler == SIG_DFL && !default_ignores(sig) && !is_stop(sig) && !spared);
            if fatal && keep_fatal { return Next::Kill(sig); }
            let t = take_pending(&mut p.sig, &mut g, sig, own);
            rearm = rearm.into_iter().chain(t.rearm).min();
            if handled {
                if a.flags & SA_RESETHAND != 0 { g.actions[sig as usize - 1] = SigAction::default(); }
                return Next::Handler(sig, a, t.timer);
            }
            if is_stop(sig) && a.handler == SIG_DFL && !spared { return Next::Stop(sig); }
            if fatal { return Next::Kill(sig); }
        }
    });
    if let Some(at) = rearm { alarm_timer().mod_timer_earlier(at); }
    next
}

/// Carry out an exit order or a fatal default action (never returns), or a stop
/// (returns once continued). Returns false for anything else.
fn act(n: &Next) -> bool {
    match *n {
        Next::Zap => process::exit_thread(0),
        Next::Kill(sig) => {
            crate::serial_println!("[proc] pid {} killed by signal {}", process::current_pid(), sig);
            process::exit_current(process::signaled(sig))
        }
        Next::Stop(sig) => { stop_current(Some(sig)); true }
        Next::Park => { stop_current(None); true }
        _ => false,
    }
}

/// Act on pending signals with default actions (terminating the process if needed).
/// Returns true if a signal with a handler is waiting: blocking system calls then give
/// up with EINTR so the handler can run on the way out.
pub fn check() -> bool {
    loop {
        match next_signal(false, false) {
            Next::Nothing => return false,
            Next::Handler(..) => return true,
            n => { act(&n); } // a stop returns once continued: look again
        }
    }
}

/// `check` for a wait inside a system call: a signal that ends the process (or an order
/// to exit) also returns true, still pending, and `deliver` carries it out on the way
/// out. Exiting right here would never unwind the system call, leaking what it holds:
/// the files a killed poll() was waiting on stayed open, so a socket's peer never saw
/// it close.
pub fn check_in_wait() -> bool {
    loop {
        match next_signal(false, true) {
            Next::Nothing => return false,
            Next::Handler(..) | Next::Kill(_) | Next::Zap => return true,
            n => { act(&n); } // a stop returns once continued: look again
        }
    }
}

/// Stop the current thread (job control) until SIGCONT or SIGKILL. `sig`: this thread
/// took the stop signal, so it stops the whole group (the other threads park when they
/// next look at their signals) and tells the parent (SIGCHLD + a WUNTRACED report).
/// None: joining a group stop another thread started.
fn stop_current(sig: Option<u8>) {
    process::with_sched(|s| {
        let cur = process::current_pid();
        let p = s.procs.get_mut(&cur).unwrap();
        let tgid = p.tgid;
        if let Some(sig) = sig {
            {
                let mut g = p.sig.group.lock();
                g.stopped = true;
                g.stop_report = Some(sig);
                g.cont_report = false;
            }
            let parent = p.ppid;
            s.send_signal(parent, SIGCHLD);
            if let Some(pp) = s.procs.get(&parent) { let q = pp.child_wq.clone(); s.defer_wake(&q); } // WUNTRACED
            s.kick_group(tgid, cur);
        }
    });
    if let Some(sig) = sig { crate::serial_println!("[proc] pid {} stopped by signal {}", process::current_pid(), sig); }
    // Sleep in the Stopped state; SIGCONT / SIGKILL (send_signal) wake us. The check and
    // the state change happen under the scheduler lock, so the wakeup can't be missed.
    loop {
        let stay = process::with_current(|p| {
            let g = p.sig.group.lock();
            let stay = g.stopped && !p.sig.zap && (p.sig.pending | g.pending) & bit(SIGKILL) == 0;
            drop(g);
            p.sig.parked = stay;
            if stay { p.state = process::State::Stopped; }
            stay
        });
        if !stay { break; }
        process::schedule();
    }
}

/// Block until a signal arrives; returns Err(EINTR) for a handled one.
pub fn interrupted() -> Result<(), i64> { if check() { Err(EINTR) } else { Ok(()) } }

/// Kernel layout of `struct rt_sigframe` (minus the FPU area, stored separately).
#[repr(C)]
#[derive(Clone, Copy)]
struct SigFrame {
    pretcode: u64,
    // struct ucontext
    uc_flags: u64,
    uc_link: u64,
    ss_sp: u64,
    ss_flags: u64,
    ss_size: u64,
    // struct sigcontext: r8..r15, rdi, rsi, rbp, rbx, rdx, rax, rcx, rsp, rip, eflags,
    // cs/gs/fs/ss, err, trapno, oldmask, cr2, fpstate, reserved[8]
    gregs: [u64; 23],
    fpstate: u64,
    reserved: [u64; 8],
    sigmask: u64,
    // siginfo_t
    info: [u64; 16],
}

pub const USER_RFLAGS: u64 = 0xCD5 | 0x100 | 0x10000 | 0x40000; // arithmetic flags, DF, TF, RF, AC

/// In `SyscallFrame::rax` for `deliver`: this isn't a system call's result, whatever it
/// looks like, so there is nothing to restart (Linux's orig_ax = -1).
pub const NO_RESTART: u64 = u64::MAX;

/// On the way out of an interrupt from user mode: `deliver` between two instructions of
/// the program, whose registers are all kept. Returns the value to put in rax.
pub fn deliver_irq(f: &mut SyscallFrame) -> u64 {
    let rax = core::mem::replace(&mut f.rax, NO_RESTART);
    deliver(f, rax)
}

/// Called on the way out of every system call: run the handler for one pending signal
/// by rewriting the return frame. `ret` is the syscall's result; returns the value to
/// put in rax.
///
/// Restarting: a sleep interrupted by a signal returns ERESTARTSYS (restart if the
/// handler has SA_RESTART) or ERESTARTNOHAND (restart only if no handler runs). Restart
/// means re-executing the `syscall` instruction (2 bytes before the return address) with
/// rax = the original syscall number; every other register is still as user space left
/// it. Without a handler (e.g. a stop and continue) the restart is transparent.
pub fn deliver(f: &mut SyscallFrame, ret: u64) -> u64 {
    let call = f.rax != NO_RESTART;
    let restart_sys = call && ret == (-ERESTARTSYS) as u64;
    let restart = restart_sys || call && ret == (-ERESTARTNOHAND) as u64;
    let next = loop {
        let n = next_signal(true, false);
        if !act(&n) { break n; }
    };
    let Next::Handler(sig, a, timer) = next else {
        // Nothing to run: rt_sigsuspend's temporary mask ends here.
        process::with_current(|p| if let Some(m) = p.sig.saved_mask.take() { p.sig.blocked = m });
        if restart { f.rcx -= 2; return f.rax; }
        return ret;
    };
    // What the handler returns to: the restarted call, or the call returning EINTR.
    let (ret, rip) = match restart {
        true if restart_sys && a.flags & SA_RESTART != 0 => (f.rax, f.rcx - 2),
        true => ((-EINTR) as u64, f.rcx),
        false => (ret, f.rcx),
    };
    push_frame(f, sig, a, ret, rip, siginfo(sig, timer), Trap::default())
}

/// A seccomp filter trapped the system call in `f`: run the SIGSYS handler, which finds
/// the call in its siginfo and the registers as they were at the `syscall` instruction
/// (rax = the number). What it leaves in the saved rax becomes the call's result. Like
/// Linux's force_sig, a blocked or unhandled SIGSYS kills.
pub fn deliver_sigsys(f: &mut SyscallFrame, t: crate::seccomp::Trap) -> u64 {
    let Some(a) = forced_action(SIGSYS) else {
        crate::serial_println!("[seccomp] pid {} killed: syscall {} trapped, SIGSYS not handled", process::current_pid(), t.nr);
        process::exit_current(process::signaled(SIGSYS))
    };
    const SYS_SECCOMP: u64 = 1;
    let mut info = [0u64; 16];
    info[0] = SIGSYS as u64 | (t.data as u64) << 32; // si_signo, si_errno
    info[1] = SYS_SECCOMP; // si_code
    info[2] = f.rcx; // si_call_addr
    info[3] = t.nr as u64 | (t.arch as u64) << 32; // si_syscall, si_arch
    push_frame(f, SIGSYS, a, f.rax, f.rcx, info, Trap::default())
}

/// Block what `a` says while its handler for `sig` runs; returns the mask to restore after.
pub fn block_for_handler(sig: u8, a: &SigAction) -> u64 {
    process::with_current(|p| {
        let old = p.sig.saved_mask.take().unwrap_or(p.sig.blocked);
        p.sig.blocked |= a.mask & !UNBLOCKABLE;
        if a.flags & SA_NODEFER == 0 { p.sig.blocked |= bit(sig); }
        old
    })
}

/// What the CPU said about the fault a signal is for: the sigcontext's trapno, err and
/// cr2. Zeros for other signals.
#[derive(Clone, Copy, Default)]
pub struct Trap { pub no: u64, pub err: u64, pub cr2: u64 }

/// The program's own instruction at `f.rcx` faulted: run the handler for `sig` right
/// there (it may repair the cause and return, to try the instruction again, or change the
/// ucontext). Like Linux's force_sig_fault, if it is blocked, ignored or not handled the
/// process dies; `what` then goes to the kernel log. Returns the value to put in rax.
pub fn deliver_fault(f: &mut SyscallFrame, sig: u8, code: i32, addr: u64, trap: Trap, what: core::fmt::Arguments) -> u64 {
    let Some(a) = forced_action(sig) else {
        let pid = process::current_pid();
        let at = crate::mm::describe_addr(pid, f.rcx).unwrap_or_default();
        crate::serial_println!("[proc] pid {}: {} (rip {:#x} {})", pid, what, f.rcx, at);
        process::exit_current(process::signaled(sig))
    };
    let mut info = [0u64; 16];
    info[0] = sig as u64; // si_signo, si_errno
    info[1] = code as u32 as u64; // si_code
    info[2] = addr; // si_addr
    push_frame(f, sig, a, f.rax, f.rcx, info, trap)
}

/// The handler for a signal that can't wait, taken; None if there is none or `sig` is
/// blocked.
fn forced_action(sig: u8) -> Option<SigAction> {
    process::with_current(|p| {
        let blocked = p.sig.blocked & bit(sig) != 0;
        let mut g = p.sig.group.lock();
        let a = g.actions[sig as usize - 1];
        if blocked || a.handler == SIG_DFL || a.handler == SIG_IGN { return None; }
        if a.flags & SA_RESETHAND != 0 { g.actions[sig as usize - 1] = SigAction::default(); }
        Some(a)
    })
}

/// The FPU as a handler finds it, whatever the program did to it (with an exception
/// unmasked and pending, say, the handler's first x87 instruction would fault).
pub fn reset_fpu() {
    #[repr(C, align(16))]
    struct Fx([u8; 512]);
    static INIT: Fx = {
        let mut b = [0; 512];
        (b[0], b[1]) = (0x7f, 0x03); // control word
        (b[24], b[25]) = (0x80, 0x1f); // MXCSR
        Fx(b)
    };
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) INIT.0.as_ptr(), options(nostack)) };
}

/// Make the return to user mode enter `a`'s handler for `sig`, on a frame from which
/// rt_sigreturn resumes at `rip` with `ret` in rax. Returns the handler's rax.
fn push_frame(f: &mut SyscallFrame, sig: u8, a: SigAction, ret: u64, rip: u64, info: [u64; 16], trap: Trap) -> u64 {
    if crate::compat::current_is_32bit() { return crate::compat::signal::push_frame(f, sig, a, ret, rip, info, trap); }
    if f.cs != 0 && !(process::USER_START..process::USER_END).contains(&a.handler) { // iretq needs a sane rip
        process::exit_current(process::signaled(SIGSEGV));
    }
    if a.flags & SA_RESTORER == 0 || a.restorer == 0 {
        crate::serial_println!("[proc] pid {}: handler for signal {} has no restorer", process::current_pid(), sig);
        process::exit_current(process::signaled(SIGSEGV));
    }

    // Lay out the frame on the alternate stack or below the red zone: FPU state, then the sigframe, aligned so
    // the handler starts as if called (rsp + 8 is 16-byte aligned).
    // An interrupted program's rsp can be anything: check_user refuses what wraps.
    let stack = frame_stack(a.flags, f.user_rsp, 128);
    let fx_addr = stack.top.wrapping_sub(512) & !63;
    let size = core::mem::size_of::<SigFrame>() as u64;
    let frame_addr = (fx_addr.wrapping_sub(size) & !15).wrapping_sub(8);
    if frame_addr < stack.limit || syscall::check_user(frame_addr, fx_addr.wrapping_add(512).wrapping_sub(frame_addr), true).is_err() {
        crate::serial_println!("[proc] pid {}: no stack room for signal {}", process::current_pid(), sig);
        process::exit_current(process::signaled(SIGSEGV));
    }
    // FPU state goes through a kernel buffer: the stack may be unmapped under us.
    #[repr(C, align(16))]
    struct Fx([u8; 512]);
    let mut fx = Fx([0; 512]);
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fx.0.as_mut_ptr(), options(nostack)) };
    let no_room = || -> ! {
        crate::serial_println!("[proc] pid {}: signal {} frame unwritable", process::current_pid(), sig);
        process::exit_current(process::signaled(SIGSEGV))
    };
    if syscall::copy_to_user(fx_addr, &fx.0).is_err() { no_room(); }

    let old_mask = block_for_handler(sig, &a);
    // After `syscall` rcx and r11 hold rip and rflags, as the instruction leaves them.
    let (rcx, r11, cs) = if f.cs == 0 { (f.rcx, f.r11, USER_CS as u64) } else { (f.ecx, f.er11, f.cs) };
    let fr = SigFrame {
        pretcode: a.restorer,
        uc_flags: 0, uc_link: 0, ss_sp: stack.alt.sp, ss_flags: stack.alt.flags as u64, ss_size: stack.alt.size,
        gregs: [f.r8, f.r9, f.r10, r11, f.r12, f.r13, f.r14, f.r15, f.rdi, f.rsi, f.rbp, f.rbx,
                f.rdx, ret, rcx, f.user_rsp, rip, f.r11, cs | (USER_DS as u64) << 48, trap.err, trap.no, old_mask, trap.cr2],
        fpstate: fx_addr,
        reserved: [0; 8],
        sigmask: old_mask,
        info,
    };
    if syscall::write_user(frame_addr, fr).is_err() { no_room(); }
    reset_fpu();

    let uc = frame_addr + 8;
    let info_addr = frame_addr + core::mem::offset_of!(SigFrame, info) as u64;
    f.rdi = sig as u64;
    f.rsi = info_addr;
    f.rdx = uc;
    f.user_rsp = frame_addr;
    f.rcx = a.handler;
    f.r11 = (f.r11 & !0x500) | 0x202; // no single-step, direction flag clear, interrupts on
    if f.cs != 0 { (f.cs, f.ss) = (USER_CS as u64, USER_DS as u64); }
    0
}

/// rt_sigreturn: the handler returned into the restorer, which made this call with rsp
/// pointing just past `pretcode`.
pub fn sigreturn(f: &mut SyscallFrame) -> Result<u64, i64> {
    let addr = f.user_rsp.wrapping_sub(8);
    let kill = || -> ! { process::exit_current(process::signaled(SIGSEGV)) };
    let Ok(fr) = syscall::read_user::<SigFrame>(addr) else { kill() };
    let g = fr.gregs;
    // iretq needs a sane rip and code segment.
    let cs = if g[18] as u16 == USER_CS32 { USER_CS32 } else { USER_CS };
    let rip = if cs == USER_CS32 { g[16] as u32 as u64 } else { g[16] };
    if !(process::USER_START..process::USER_END).contains(&rip) || g[15] >> 47 != 0 { kill(); }
    // FPU state: copy into a kernel buffer, sanitize MXCSR (reserved bits would #GP), restore.
    if fr.fpstate % 16 != 0 { kill(); }
    #[repr(C, align(16))]
    struct Fx([u8; 512]);
    let mut fx = Fx([0; 512]);
    if syscall::copy_from_user(&mut fx.0, fr.fpstate).is_err() { kill(); }
    let mxcsr = u32::from_le_bytes(fx.0[24..28].try_into().unwrap()) & 0xFFFF;
    fx.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    fx.0[28..32].copy_from_slice(&0u32.to_le_bytes());
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fx.0.as_ptr(), options(nostack)) };

    f.r8 = g[0]; f.r9 = g[1]; f.r10 = g[2];
    f.r12 = g[4]; f.r13 = g[5]; f.r14 = g[6]; f.r15 = g[7];
    f.rdi = g[8]; f.rsi = g[9]; f.rbp = g[10]; f.rbx = g[11]; f.rdx = g[12];
    f.user_rsp = g[15];
    f.rcx = rip;
    f.r11 = (g[17] & USER_RFLAGS) | 0x202;
    // By iretq: only `syscall` instructions may lose rcx and r11.
    (f.ecx, f.er11) = (g[14], g[3]);
    (f.cs, f.ss) = (cs as u64, USER_DS as u64);
    f.rax = NO_RESTART;
    let _ = sigaltstack(Some(AltStack { sp: fr.ss_sp, flags: fr.ss_flags as u32, size: fr.ss_size }), f.user_rsp);
    process::with_current(|p| p.sig.blocked = fr.sigmask & !UNBLOCKABLE);
    Ok(g[13]) // rax: the interrupted syscall's result, or the program's own
}

// ---------------- system calls ----------------

pub fn sys_rt_sigaction(sig: u64, act: u64, oldact: u64, size: u64) -> Result<u64, i64> {
    if size != 8 { return Err(EINVAL); }
    let new: Option<SigAction> = if act != 0 { Some(syscall::read_user(act)?) } else { None };
    let old = set_action(sig, new)?;
    if oldact != 0 { syscall::write_user(oldact, old)?; }
    Ok(0)
}

/// Look up, and with `new` change, what `sig` does.
pub fn set_action(sig: u64, new: Option<SigAction>) -> Result<SigAction, i64> {
    if sig == 0 || sig > 64 { return Err(EINVAL); }
    let sig = sig as u8;
    if new.is_some() && (sig == SIGKILL || sig == SIGSTOP) { return Err(EINVAL); }
    let (old, rearm) = process::with_current(|p| {
        let grp = p.sig.group.clone();
        let mut g = grp.lock();
        let slot = &mut g.actions[sig as usize - 1];
        let old = *slot;
        if let Some(n) = new {
            *slot = n;
            // Setting a signal to be ignored discards it if pending (POSIX; only this
            // thread's own pending set is looked at, plus the process's).
            let ignored = n.handler == SIG_IGN || (n.handler == SIG_DFL && default_ignores(sig));
            if ignored {
                p.sig.pending &= !bit(sig);
                g.pending &= !bit(sig);
            }
            return (old, posix_timers::action_changed(&mut g, sig, ignored));
        }
        (old, None)
    });
    if let Some(at) = rearm { arm_alarm(at); }
    Ok(old)
}

pub fn sys_rt_sigprocmask(how: u64, set: u64, oldset: u64, size: u64) -> Result<u64, i64> {
    if size != 8 { return Err(EINVAL); }
    let new: Option<u64> = if set != 0 { Some(syscall::read_user(set)?) } else { None };
    let old = process::with_current(|p| p.sig.blocked);
    if let Some(n) = new {
        let n = n & !UNBLOCKABLE;
        let m = match how { 0 => old | n, 1 => old & !n, 2 => n, _ => return Err(EINVAL) };
        process::with_current(|p| p.sig.blocked = m);
    }
    if oldset != 0 { syscall::write_user(oldset, old)?; }
    Ok(0)
}

pub fn sys_rt_sigpending(set: u64, size: u64) -> Result<u64, i64> {
    if size != 8 { return Err(EINVAL); }
    let p = process::with_current(|p| (p.sig.pending | p.sig.group.lock().pending) & p.sig.blocked);
    syscall::write_user(set, p)?;
    Ok(0)
}

/// Block `mask` instead until `restore_temporary_mask`, or until a signal's handler
/// returns (ppoll/epoll_pwait-style: the handler runs with the old mask saved in its
/// frame).
pub fn set_temporary_mask(mask: u64) {
    process::with_current(|p| { p.sig.saved_mask = Some(p.sig.blocked); p.sig.blocked = mask & !UNBLOCKABLE; });
}

/// The mask from before `set_temporary_mask` (no signal was taken during the call).
pub fn restore_temporary_mask() {
    process::with_current(|p| if let Some(m) = p.sig.saved_mask.take() { p.sig.blocked = m });
}

/// rt_sigsuspend / pause: wait for a signal (with `mask` temporarily blocked).
pub fn sys_sigsuspend(mask: Option<u64>) -> Result<u64, i64> {
    if let Some(m) = mask {
        process::with_current(|p| { p.sig.saved_mask = Some(p.sig.blocked); p.sig.blocked = m & !UNBLOCKABLE; });
    }
    // Nothing wakes this queue: only a signal ends the wait.
    let never = crate::sync::WaitQueue::new();
    loop {
        if check() { return Err(EINTR); }
        let _ = never.wait_event_interruptible(|| false);
    }
}

/// rt_sigtimedwait (sigwait, sigwaitinfo): take a pending signal in `set` without running
/// a handler, waiting for one until the timeout (null: for ever; EAGAIN). They count as
/// blocked meanwhile. Another signal's handler ends the wait: EINTR.
pub fn sys_rt_sigtimedwait(set: u64, info: u64, timeout: u64, size: u64) -> Result<u64, i64> {
    if size != 8 { return Err(EINVAL); }
    let set = syscall::read_user::<u64>(set)? & !UNBLOCKABLE;
    let timeout = if timeout == 0 { None } else { Some(syscall::timespec_ns(syscall::read_user(timeout)?)?) };
    let mut got = take_in(set);
    if got.is_none() && timeout != Some(0) {
        let (q, blocked) = process::with_current(|p| (p.sig.group.lock().sfd_wq.clone(), p.sig.blocked));
        set_temporary_mask(blocked | set);
        let deadline = timeout.map(|ns| crate::time::monotonic_ns().saturating_add(ns));
        process::wait_interruptible(&[&q], deadline, EINTR, || { got = take_in(set); got.is_some() })?;
        restore_temporary_mask();
    }
    let (sig, timer) = got.ok_or(EAGAIN)?;
    if info != 0 {
        let i = siginfo(sig, timer);
        if crate::compat::current_is_32bit() { syscall::write_user(info, crate::compat::signal::siginfo32(sig, &i))?; }
        else { syscall::write_user(info, i)?; }
    }
    Ok(sig as u64)
}

/// setitimer(ITIMER_REAL) / alarm(): SIGALRM after a delay (µs), then every
/// `interval_us` if non-zero. Returns the previous (time left, interval) in µs.
/// `SigState::alarm` holds (deadline, interval) in monotonic ns; one kernel timer is
/// armed for the earliest alarm of any process.
pub fn set_alarm(value_us: u64, interval_us: u64) -> (u64, u64) {
    let now = crate::time::monotonic_ns();
    let old = process::with_current(|p| {
        let mut g = p.sig.group.lock();
        let old = g.alarm;
        g.alarm_wait = false;
        g.alarm = if value_us == 0 { None } else { Some((now.saturating_add(value_us.saturating_mul(1000)), interval_us.saturating_mul(1000))) };
        old
    });
    if value_us != 0 { alarm_timer().mod_timer_earlier(now.saturating_add(value_us.saturating_mul(1000))); }
    match old {
        Some((at, iv)) => (at.saturating_sub(now).div_ceil(1000), iv / 1000),
        None => (0, 0),
    }
}

pub fn get_alarm() -> (u64, u64) {
    let now = crate::time::monotonic_ns();
    match process::with_current(|p| p.sig.group.lock().alarm) {
        Some((at, iv)) => (at.saturating_sub(now).div_ceil(1000), iv / 1000),
        None => (0, 0),
    }
}

/// The time after which the next expiry of a timer with period `iv` may come, at `now`. A
/// period shorter than its signal takes to handle would otherwise be due again whenever
/// the handler returns, and the program itself would never run another instruction.
pub fn rearm_from(now: u64, iv: u64) -> u64 {
    const GAP_NS: u64 = 200_000;
    if iv < GAP_NS { now.saturating_add(GAP_NS) } else { now }
}

/// SIGALRM was dequeued: a periodic alarm waiting for that (`alarm_wait`) moves to its
/// first period after now. Returns the expiry to arm the alarm timer for.
pub fn alarm_dequeued(g: &mut SigGroup) -> Option<u64> {
    if !core::mem::take(&mut g.alarm_wait) { return None; }
    let (at, iv) = g.alarm?;
    let now = rearm_from(crate::time::monotonic_ns(), iv);
    let n = 1 + now.saturating_sub(at) / iv;
    let at = at.saturating_add(n.saturating_mul(iv));
    g.alarm = Some((at, iv));
    Some(at)
}

/// Arm the alarm timer for `at`, if it isn't armed for something earlier.
pub fn arm_alarm(at: u64) { alarm_timer().mod_timer_earlier(at); }

/// The alarm timer, and the deadline it is armed for.
struct AlarmTimer { t: crate::timer::Timer, at: crate::sync::SpinLock<u64> }
impl AlarmTimer {
    /// Under the lock: of two CPUs that both found it not armed, the later deadline would
    /// win if it came second. (If it expires meanwhile, `fire_alarms` looks at every
    /// deadline, which the caller has already stored.)
    fn mod_timer_earlier(&self, at: u64) {
        let mut armed = self.at.lock();
        if !self.t.pending() || at < *armed {
            *armed = at;
            self.t.mod_timer(at);
        }
    }
}

fn alarm_timer() -> &'static AlarmTimer {
    static T: spin::Once<AlarmTimer> = spin::Once::new();
    T.call_once(|| AlarmTimer { t: crate::timer::Timer::new("alarms", fire_alarms), at: crate::sync::SpinLock::new(0) })
}

/// Timer callback (softirq): send SIGALRM for every expired alarm and the signals of
/// expired POSIX timers, and re-arm the timer for the next one.
fn fire_alarms() {
    let now = crate::time::monotonic_ns();
    let next = process::with_sched(|s| {
        let mut due = alloc::vec::Vec::new();
        let mut next = u64::MAX;
        let mut timers = alloc::vec::Vec::new();
        // One alarm per process: look at each group once, through its leader (which
        // stays in the table, maybe as a zombie, while any thread lives).
        for p in s.procs.values_mut().filter(|p| p.pid == p.tgid) {
            let mut g = p.sig.group.lock();
            for t in g.timers.iter_mut() {
                match t.due() {
                    Some(at) if now >= at => if t.expire() { timers.push((p.pid, t.notify, t.signo)); },
                    Some(at) => next = next.min(at),
                    None => {}
                }
            }
            if let Some((at, iv)) = g.alarm {
                if g.alarm_wait { continue; }
                if now >= at {
                    // Periodic: re-armed once its SIGALRM is dequeued (alarm_dequeued).
                    if iv > 0 { g.alarm_wait = true; } else { g.alarm = None; }
                    due.push(p.pid);
                } else {
                    next = next.min(at);
                }
            }
        }
        // An ignored SIGALRM is never dequeued: the periodic alarm then stays stopped, as
        // on Linux, until setitimer/alarm sets it again.
        for pid in due { s.send_signal(pid, SIGALRM); }
        for (pid, to, sig) in timers {
            let sent = match to { Notify::Thread(tid) => s.send_thread_signal(tid, sig), _ => s.send_signal(pid, sig) };
            // Dropped (ignored): a periodic timer waits for that to change (action_changed).
            if !sent { if let Some(p) = s.procs.get(&pid) {
                p.sig.group.lock().timers.iter_mut().filter(|t| t.notify == to && t.signo == sig).for_each(|t| t.queued = false);
            } }
        }
        next
    });
    if next != u64::MAX { alarm_timer().mod_timer_earlier(next); }
}
