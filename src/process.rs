//! Tasks (user processes and kernel threads) and the scheduler.
//!
//! Every task has its own kernel stack; the kernel switches between tasks by switching
//! kernel stacks (`switch`). The kernel is not preemptible: kernel code only gives up the
//! CPU by sleeping (`schedule` after marking itself not running). User code is preempted
//! on the way back to user mode: the timer tick (timeslice) and wakeups set the per-CPU
//! `need_resched` flag, acted on when an interrupt returns to ring 3.
//!
//! Scheduling: a FIFO run queue of runnable tasks (round robin). The task on a CPU is not
//! on the run queue. A task that sleeps sets its state (`Interruptible`,
//! `Uninterruptible`, `Stopped`) and calls `schedule`; waking (`wake_up_process`, signal
//! delivery) sets it back to `Running` and queues it. When nothing is runnable the CPU's
//! idle task runs `sti; hlt`. Sleeping always goes through `sync::WaitQueue`, which
//! registers before checking the condition, so wakeups can't be lost.
//!
//! Pid 0 is the boot thread, an ordinary kernel task: it parents the first shell and
//! reaps orphans. The idle task of each CPU is a hidden task (`Kind::Idle`).
//!
//! Address space layout (per process):
//!   0x0000_0000..0x4000_0000      first GiB: unmapped (null-pointer guard)
//!   0x4000_0000..0x80_0000_0000   user space, private to the process (~511 GiB)
//!     0x4040_0000                 programs are linked here (< 2 GiB for the small code model)
//!     0x10_0000_0000              mmap() region
//!     0x7F_FFFF_F000              top of the user stack (guard page above)
//!   higher half                   physical memory map, heap, kernel stacks (shared)
//!
//! Each process has its own PML4 and its own PML3 for slot 0 (entries 1..512 belong to the
//! process; entry 0 stays empty). The kernel lives entirely in the higher half.
use crate::elf::{self, PF_W, PF_X};
use crate::vfs::{self, FileRef, FsContext};
use crate::memory::{self, Memory};
use crate::sync::percpu::{self, this_cpu};
use crate::sync::{SpinLock, WaitQueue};
use crate::syscall::errno::*;
use crate::syscall::{self, SyscallFrame};
use crate::{gdt, serial_println};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::instructions::interrupts;
use x86_64::registers::control::Cr3;
use x86_64::registers::model_specific::FsBase;
use x86_64::structures::paging::{
    mapper::TranslateResult, FrameAllocator, FrameDeallocator, Mapper, Page, PageTable,
    PageTableFlags as F, PhysFrame, Size4KiB, Translate,
};
use x86_64::VirtAddr;

pub const USER_START: u64 = 0x4000_0000;
pub const USER_END: u64 = 1 << 39;
pub const STACK_TOP: u64 = USER_END - 0x1000;
pub const STACK_SIZE: u64 = 256 * 1024;
pub const MMAP_BASE: u64 = 0x10_0000_0000;
pub const KSTACK_SIZE: usize = 64 * 1024;

pub const SIGINT: u8 = 2;
pub const SIGILL: u8 = 4;
pub const SIGFPE: u8 = 8;
pub const SIGKILL: u8 = 9;
pub const SIGSEGV: u8 = 11;
pub const SIGPIPE: u8 = 13;
pub const SIGTERM: u8 = 15;

/// Linux wait status for a normal exit.
pub fn exited(code: u64) -> i32 { ((code & 0xff) << 8) as i32 }
/// Linux wait status for death by signal.
pub fn signaled(sig: u8) -> i32 { (sig & 0x7f) as i32 }

pub const DEFAULT_ENV: &[&str] = &["HOME=/root", "PATH=/bin:/usr/bin:/disk/bin", "TERM=linux", "OS=rust-os", "SHELL=/bin/sh", "USER=root"];

pub type Pid = u64;

/// Idle task pids: hidden from ps, never on the run queue.
pub const IDLE_PID_BASE: Pid = u64::MAX - percpu::MAX_CPUS as u64;
pub fn idle_pid(cpu: usize) -> Pid { IDLE_PID_BASE + cpu as u64 }

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    /// On a CPU or on the run queue.
    Running,
    /// Sleeping; signals wake it.
    Interruptible,
    /// Sleeping; only an explicit wakeup ends it.
    Uninterruptible,
    /// Stopped by job control: only SIGCONT or SIGKILL wakes it.
    Stopped,
    Zombie(i32),
    /// A kernel thread that finished: freed once it has switched away.
    Dead,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind { User, Kernel, Idle }

/// x87/SSE register state (FXSAVE format).
#[repr(C, align(16))]
#[derive(Clone)]
pub struct FxArea([u8; 512]);

fn fxsave(a: &mut FxArea) {
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) a.0.as_mut_ptr(), options(nostack)) };
}
fn fxrstor(a: &FxArea) {
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) a.0.as_ptr(), options(nostack)) };
}

/// A kernel stack. `u128` elements make it 16-byte aligned.
pub(crate) struct KStack(Box<[u128]>);

/// Kernel stack bytes currently allocated (leak checks).
pub static KSTACK_BYTES: AtomicU64 = AtomicU64::new(0);

impl KStack {
    pub(crate) fn new() -> Self {
        KSTACK_BYTES.fetch_add(KSTACK_SIZE as u64, Ordering::Relaxed);
        KStack(vec![0u128; KSTACK_SIZE / 16].into_boxed_slice())
    }
    fn top(&self) -> u64 { self.0.as_ptr() as u64 + KSTACK_SIZE as u64 }

    /// Lay out the stack so that the first `switch` to it "returns" into
    /// `user_entry_trampoline`, which pops `frame` and `sysretq`s to user mode.
    fn prepare(&mut self, frame: &SyscallFrame) -> u64 {
        let top = self.top();
        let mut sp = top - core::mem::size_of::<SyscallFrame>() as u64;
        unsafe {
            (sp as *mut SyscallFrame).write(*frame);
            sp -= 8;
            (sp as *mut u64).write(user_entry_trampoline as *const () as u64);
            for _ in 0..6 { sp -= 8; (sp as *mut u64).write(0); } // callee-saved regs for `switch`
        }
        sp
    }

    /// Lay out the stack so that the first `switch` to it "returns" into `entry` with
    /// `arg` in r12 (and the stack 16-byte aligned, as at a call site).
    pub(crate) fn prepare_kernel(&mut self, entry: u64, arg: u64) -> u64 {
        let ret = self.top() - 24; // after `ret`, rsp = top - 16
        unsafe {
            (ret as *mut u64).write(entry);
            // switch pops r15, r14, r13, r12, rbx, rbp (lowest address first)
            let regs = [0u64, 0, 0, arg, 0, 0];
            for (i, v) in regs.iter().enumerate() { ((ret - 48 + 8 * i as u64) as *mut u64).write(*v); }
        }
        ret - 48
    }
}

impl Drop for KStack {
    fn drop(&mut self) { KSTACK_BYTES.fetch_sub(KSTACK_SIZE as u64, Ordering::Relaxed); }
}

pub struct AddressSpace { pub l4: PhysFrame, pub brk_start: u64, pub brk: u64, pub mmap_next: u64 }

#[derive(Clone)]
pub struct Fd { pub file: FileRef, pub cloexec: bool }

pub struct Process {
    pub pid: Pid,
    pub ppid: Pid,
    pub pgid: Pid,
    pub name: String,
    pub state: State,
    pub kind: Kind,
    /// Queued on the run queue.
    on_rq: bool,
    /// Running on a CPU (or still switching away from it).
    on_cpu: bool,
    kernel_rsp: u64,
    kstack: Option<KStack>,
    pub space: Option<AddressSpace>,
    fs_base: u64,
    fx: Box<FxArea>,
    pub fds: Vec<Option<Fd>>,
    /// Root and working directory in the VFS. Taken out (never dropped) under SCHED:
    /// dropping the last reference to a dentry may do I/O.
    pub fs: Option<crate::vfs::FsContext>,
    /// Pending/blocked signals, handlers, alarm.
    pub sig: crate::signal::SigState,
    /// argv joined with NULs (/proc/<pid>/cmdline) and the program path as given to
    /// execve (for ps); `exe_path` is where it is in the VFS (/proc/<pid>/exe). Like
    /// `fs`, taken out under SCHED and dropped outside it.
    pub cmdline: Vec<u8>,
    pub exe: String,
    pub exe_path: Option<vfs::Path>,
    /// Timer ticks spent running this process, and the tick it was created.
    pub cpu_ticks: u64,
    pub start_tick: u64,
    pub umask: u32,
    /// Woken when a child exits, stops or continues (wait4).
    pub child_wq: Arc<WaitQueue>,
    /// Ends timed sleeps (`wait_on` with a deadline); made on first use, then reused.
    sleep_timer: Option<crate::timer::Timer>,
    /// Kernel threads: stop flag and exit notification.
    pub kthread: Option<Arc<crate::kthread::KthreadInfo>>,
}

impl Process {
    /// A task with nothing in it yet.
    fn new(pid: Pid, ppid: Pid, name: String, kind: Kind, fx: Box<FxArea>) -> Process {
        Process {
            pid, ppid, pgid: pid, name, state: State::Running, kind, on_rq: false, on_cpu: false,
            kernel_rsp: 0, kstack: None, space: None, fs_base: 0, fx,
            fds: Vec::new(), fs: None, exe_path: None,
            sig: if kind == Kind::User { crate::signal::SigState::new() } else { crate::signal::SigState::ignore_all() },
            cmdline: Vec::new(), exe: String::new(), cpu_ticks: 0,
            start_tick: crate::task::timer::ticks(), umask: 0o022, child_wq: WaitQueue::new_arc(), sleep_timer: None, kthread: None,
        }
    }
    pub fn is_user(&self) -> bool { self.kind == Kind::User }
}

fn cmdline_of(argv: &[String]) -> Vec<u8> {
    let mut v = Vec::new();
    for a in argv { v.extend_from_slice(a.as_bytes()); v.push(0); }
    v
}

fn state_char(p: &Process) -> char {
    match p.state {
        State::Running => 'R',
        State::Interruptible => 'S',
        State::Uninterruptible => 'D',
        State::Stopped => 'T',
        State::Zombie(_) | State::Dead => 'Z',
    }
}

/// The open file on descriptor `fd` of process `pid` (/proc/<pid>/fd/N).
pub fn fd_file(pid: Pid, fd: usize) -> Option<FileRef> {
    with_sched(|s| s.procs.get(&pid).and_then(|p| p.fds.get(fd)).and_then(|f| f.as_ref()).map(|f| f.file.clone()))
}

/// The open descriptors of process `pid`.
pub fn fd_list(pid: Pid) -> Vec<usize> {
    with_sched(|s| s.procs.get(&pid).map(|p| p.fds.iter().enumerate().filter(|(_, f)| f.is_some()).map(|(i, _)| i).collect()))
        .unwrap_or_default()
}

/// Where the program of process `pid` is (/proc/<pid>/exe).
pub fn exe_path(pid: Pid) -> Option<vfs::Path> { with_sched(|s| s.procs.get(&pid).and_then(|p| p.exe_path.clone())) }

/// The root and working directory of process `pid`.
pub fn fs_context(pid: Pid) -> Option<FsContext> { with_sched(|s| s.procs.get(&pid).and_then(|p| p.fs.clone())) }

/// What /proc shows about a process.
pub struct ProcInfo {
    pub pid: Pid, pub ppid: Pid, pub pgid: Pid, pub state: char, pub name: String,
    pub cmdline: Vec<u8>, pub exe: String, pub cpu_ticks: u64, pub start_tick: u64, pub mem_kb: u64,
    pub kernel_thread: bool,
}

pub fn proc_info(pid: Pid) -> Option<ProcInfo> { procs_info().into_iter().find(|p| p.pid == pid) }

/// Every task but the idle tasks (kernel threads included, like Linux's ps shows them).
pub fn procs_info() -> Vec<ProcInfo> {
    with_sched(|s| {
        s.procs.values().filter(|p| p.kind != Kind::Idle).map(|p| ProcInfo {
            pid: p.pid, ppid: p.ppid, pgid: p.pgid, state: state_char(p),
            name: p.name.clone(), cmdline: p.cmdline.clone(), exe: p.exe.clone(),
            cpu_ticks: p.cpu_ticks, start_tick: p.start_tick,
            mem_kb: p.space.as_ref().map(|sp| (sp.brk - sp.brk_start + (sp.mmap_next - MMAP_BASE)) / 1024).unwrap_or(0),
            kernel_thread: p.kind != Kind::User,
        }).collect()
    })
}

/// From the timer tick: charge it to whoever is running.
pub fn tick() {
    let Some(mut g) = SCHED.try_lock() else { return };
    let Some(s) = g.as_mut() else { return };
    let c = this_cpu().current.load(Ordering::Relaxed);
    if let Some(p) = s.procs.get_mut(&c) { if p.kind != Kind::Idle { p.cpu_ticks += 1; } }
}

pub struct Scheduler {
    pub procs: BTreeMap<Pid, Box<Process>>,
    rq: VecDeque<Pid>,
    /// Wait queues to wake once the scheduler lock is dropped (waking a queue takes the
    /// queue's lock, which comes before this one: see sync/mod.rs).
    deferred_wakes: Vec<Arc<WaitQueue>>,
    kernel_l4: PhysFrame,
    fx_init: Box<FxArea>,
}

static SCHED: SpinLock<Option<Scheduler>> = SpinLock::new(None);
static NEXT_PID: AtomicU64 = AtomicU64::new(1);
/// The pid of /bin/sh started at boot; orphans are re-parented to it.
pub static INIT_PID: AtomicU64 = AtomicU64::new(0);

/// Lock the scheduler (an IRQ-saving spinlock: interrupt handlers wake tasks too).
/// Wait queues queued with `Scheduler::defer_wake` are woken after it is released.
pub fn with_sched<R>(f: impl FnOnce(&mut Scheduler) -> R) -> R {
    let (r, wakes) = {
        let mut g = SCHED.lock();
        let s = g.as_mut().expect("process::init not called");
        let r = f(s);
        (r, core::mem::take(&mut s.deferred_wakes))
    };
    for q in wakes { q.wake_all(); }
    r
}

pub fn with_current<R>(f: impl FnOnce(&mut Process) -> R) -> R {
    let c = current_pid();
    with_sched(|s| f(s.procs.get_mut(&c).expect("current task missing")))
}

pub fn current_pid() -> Pid { this_cpu().current.load(Ordering::Relaxed) }

/// May the current context sleep (scheduler up, not in an interrupt, softirq or under
/// a spinlock)? Drivers use it to choose between sleeping and polling.
pub fn can_sleep() -> bool { !crate::sync::percpu::in_atomic() && sched_running() }

/// Is the scheduler up (so the current context is a task that can sleep)?
pub fn sched_running() -> bool { SCHED.lock().is_some() }

impl Scheduler {
    /// Make a sleeping task runnable. Returns whether it was sleeping.
    pub fn wake(&mut self, pid: Pid) -> bool {
        let Some(p) = self.procs.get_mut(&pid) else { return false };
        match p.state {
            State::Interruptible | State::Uninterruptible => {
                p.state = State::Running;
                self.enqueue(pid);
                true
            }
            _ => false,
        }
    }

    /// Put a Running task on the run queue unless it is on a CPU or already queued.
    fn enqueue(&mut self, pid: Pid) {
        let p = self.procs.get_mut(&pid).unwrap();
        if p.on_rq || p.on_cpu || p.kind == Kind::Idle { return; }
        p.on_rq = true;
        self.rq.push_back(pid);
        // UP-only: the woken task can only run on this CPU, so this CPU reschedules. With
        // several CPUs the flag (or an IPI) must go to the CPU that should run it.
        percpu::set_need_resched();
    }

    /// Wake `queue` once the scheduler lock is released.
    pub fn defer_wake(&mut self, queue: &Arc<WaitQueue>) { self.deferred_wakes.push(queue.clone()); }

    /// Post `sig` to `pid` (unless it would be ignored) and wake it if the signal should.
    /// Kernel threads never receive signals. Returns whether the signal was queued.
    pub fn send_signal(&mut self, pid: Pid, sig: u8) -> bool {
        let Some(p) = self.procs.get_mut(&pid) else { return false };
        if p.kind != Kind::User || matches!(p.state, State::Zombie(_) | State::Dead) { return false; }
        let was_stopped = p.sig.stopped;
        let queued = crate::signal::post(p, sig);
        let continued = was_stopped && !p.sig.stopped;
        let wake = match p.state {
            State::Interruptible => p.sig.deliverable() != 0,
            State::Stopped => continued || sig == SIGKILL,
            _ => false,
        };
        let parent = p.ppid;
        if wake { p.state = State::Running; self.enqueue(pid); }
        if continued {
            // WCONTINUED report for the parent.
            if let Some(pp) = self.procs.get(&parent) { let q = pp.child_wq.clone(); self.defer_wake(&q); }
        }
        queued
    }

    /// The next task to run on this CPU: the head of the run queue, else idle.
    fn pick_next(&mut self, prev: Pid) -> Pid {
        for _ in 0..self.rq.len() {
            let Some(pid) = self.rq.pop_front() else { break };
            let Some(p) = self.procs.get_mut(&pid) else { continue };
            p.on_rq = false;
            if p.state != State::Running { continue; }
            if p.on_cpu && pid != prev {
                // Still switching away on another CPU: try it again later.
                p.on_rq = true;
                self.rq.push_back(pid);
                continue;
            }
            return pid;
        }
        idle_pid(percpu::cpu_id())
    }

    pub fn has_runnable(&self) -> bool { !self.rq.is_empty() }
}

pub fn init() {
    let mut fx = Box::new(FxArea([0; 512]));
    let mxcsr: u32 = 0x1F80; // Linux default: all FP exceptions masked
    unsafe { core::arch::asm!("fninit", "ldmxcsr [{}]", in(reg) &mxcsr, options(nostack)) };
    fxsave(&mut fx);
    // Pid 0: the boot thread, which is running this.
    let mut boot = Process::new(0, 0, "kernel".to_string(), Kind::Kernel, fx.clone());
    boot.pgid = 0;
    boot.cmdline = b"kernel".to_vec();
    boot.on_cpu = true;
    boot.start_tick = 0;
    // This CPU's idle task.
    let cpu = percpu::cpu_id();
    let ipid = idle_pid(cpu);
    let mut idle = Process::new(ipid, 0, alloc::format!("idle/{}", cpu), Kind::Idle, fx.clone());
    let mut ks = KStack::new();
    idle.kernel_rsp = ks.prepare_kernel(idle_entry as *const () as u64, 0);
    idle.kstack = Some(ks);
    let kernel_l4 = memory::with(|m| m.kernel_l4);
    let mut procs = BTreeMap::new();
    procs.insert(0, Box::new(boot));
    procs.insert(ipid, Box::new(idle));
    this_cpu().current.store(0, Ordering::Relaxed);
    *SCHED.lock() = Some(Scheduler {
        procs, rq: VecDeque::new(), deferred_wakes: Vec::new(), kernel_l4, fx_init: fx,
    });
    crate::kthread::init();
    // Periodic page-cache writeback (a kernel thread, so it needs the scheduler).
    crate::vfs::pagecache::start_flusher();
}

fn set_kernel_stack(top: u64) {
    gdt::set_rsp0(VirtAddr::new(top));
    syscall::set_kernel_stack(top);
}

/// Give the CPU to the next runnable task. If the current task is still `Running` it
/// goes to the back of the run queue (a yield); otherwise it stays off the queue until
/// something wakes it. Must not be called in atomic context.
#[track_caller]
pub fn schedule() {
    percpu::might_sleep();
    let enabled = interrupts::are_enabled();
    interrupts::disable();
    let cpu = this_cpu();
    let switch_to = {
        let mut guard = SCHED.lock();
        let s = guard.as_mut().expect("process::init not called");
        let prev = cpu.current.load(Ordering::Relaxed);
        {
            let p = s.procs.get_mut(&prev).unwrap();
            if p.state == State::Running && p.kind != Kind::Idle && !p.on_rq {
                p.on_rq = true;
                s.rq.push_back(prev);
            }
        }
        cpu.need_resched.store(false, Ordering::Relaxed);
        let next = s.pick_next(prev);
        if next == prev {
            None
        } else {
            let p = s.procs.get_mut(&prev).unwrap();
            p.fs_base = FsBase::read().as_u64();
            fxsave(&mut p.fx);
            let save: *mut u64 = &mut p.kernel_rsp;
            let kernel_l4 = s.kernel_l4;
            let n = s.procs.get_mut(&next).unwrap();
            n.on_cpu = true;
            fxrstor(&n.fx);
            FsBase::write(VirtAddr::new(n.fs_base));
            let l4 = n.space.as_ref().map(|sp| sp.l4).unwrap_or(kernel_l4);
            let (cur_l4, flags) = Cr3::read();
            if cur_l4 != l4 { unsafe { Cr3::write(l4, flags) }; }
            if let Some(k) = &n.kstack { set_kernel_stack(k.top()); }
            let load = n.kernel_rsp;
            cpu.prev.store(prev, Ordering::Relaxed);
            cpu.current.store(next, Ordering::Relaxed);
            Some((save, load))
        }
    };
    if let Some((save, load)) = switch_to {
        unsafe { switch(save, load) };
        finish_task_switch();
    }
    if enabled { interrupts::enable(); }
}

/// Runs in the task we just switched to (also first thing in a new task): the previous
/// task is now off its stack. Free it if it was a dead kernel thread, requeue it if it
/// was woken while switching out, tell the parent if it became a zombie.
pub(crate) extern "C" fn finish_task_switch() {
    let prev = this_cpu().prev.load(Ordering::Relaxed);
    let mut dead = None;
    with_sched(|s| {
        let Some(p) = s.procs.get_mut(&prev) else { return };
        p.on_cpu = false;
        match p.state {
            State::Dead => dead = s.procs.remove(&prev),
            State::Zombie(_) => {
                let parent = p.ppid;
                if let Some(pp) = s.procs.get(&parent) { let q = pp.child_wq.clone(); s.defer_wake(&q); }
            }
            State::Running if p.kind != Kind::Idle && !p.on_rq => s.enqueue(prev),
            _ => {}
        }
    });
    // Outside the lock: frees the kernel stack and tells kthread_stop.
    if let Some(d) = dead { crate::kthread::reaped(d); }
}

/// Create a kernel thread: its own kernel stack, the kernel address space, first
/// switched to at `entry` with `arg` in r12. Queued to run.
pub(crate) fn spawn_kernel(name: &str, entry: u64, arg: u64, info: Arc<crate::kthread::KthreadInfo>) -> Pid {
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let mut ks = KStack::new();
    let rsp = ks.prepare_kernel(entry, arg);
    with_sched(|s| {
        let mut p = Process::new(pid, 0, name.to_string(), Kind::Kernel, s.fx_init.clone());
        p.pgid = 0;
        p.kernel_rsp = rsp;
        p.kstack = Some(ks);
        p.kthread = Some(info);
        s.procs.insert(pid, Box::new(p));
        s.enqueue(pid);
    });
    pid
}

// ---------------- sleeping (the interface sync::waitqueue uses) ----------------

/// Mark the current task sleeping (on a wait queue it has just joined). A deadline is
/// enforced by the caller's timer (`wait_on`), not here.
pub fn prepare_sleep(interruptible: bool) {
    let c = current_pid();
    with_sched(|s| {
        let p = s.procs.get_mut(&c).unwrap();
        p.state = if interruptible { State::Interruptible } else { State::Uninterruptible };
    });
}

/// The current task's sleep timer (wakes it when it fires).
pub fn sleep_timer() -> crate::timer::Timer {
    with_current(|p| {
        let pid = p.pid;
        p.sleep_timer.get_or_insert_with(|| crate::timer::Timer::new("sleep", move || { wake_up_process(pid); })).clone()
    })
}

/// Give up the CPU unless something woke us since `prepare_sleep`.
pub fn sleep() {
    if with_current(|p| p.state != State::Running) { schedule(); }
}

/// Back to running (after a wait).
pub fn finish_sleep() {
    with_current(|p| p.state = State::Running);
}

/// Make a sleeping task runnable. Any context.
pub fn wake_up_process(pid: Pid) -> bool {
    match SCHED.lock().as_mut() { Some(s) => s.wake(pid), None => false }
}

/// Does the current task have a signal to act on?
pub fn signal_pending() -> bool {
    with_current(|p| p.sig.deliverable() != 0)
}

/// Is anything waiting to run? (The idle loop.)
pub fn has_runnable() -> bool { SCHED.lock().as_ref().is_some_and(|s| s.has_runnable()) }

/// An interruptible wait for a system call. Signals with default actions (stop and
/// continue, ignored ones; fatal ones don't return) are dealt with here and the wait
/// goes on, deadline unchanged. A signal with a handler ends the wait with `Err(intr)`.
/// Returns Ok(true) once `cond` holds, Ok(false) at the deadline.
pub fn wait_interruptible(queues: &[&WaitQueue], deadline_ns: Option<u64>, intr: i64, mut cond: impl FnMut() -> bool) -> Result<bool, i64> {
    use crate::sync::{wait_on, WaitError, WaitOpts};
    loop {
        match wait_on(queues, WaitOpts { interruptible: true, deadline_ns }, &mut cond) {
            Ok(()) => return Ok(true),
            Err(WaitError::TimedOut) => return Ok(false),
            Err(WaitError::Interrupted) => if check_signals() { return Err(intr) },
        }
    }
}

/// Sleep until `deadline_ns` (monotonic). A signal with a handler ends it early: Err(EINTR).
pub fn sleep_until_ns(deadline_ns: u64) -> Result<(), i64> {
    let q = WaitQueue::new(); // nothing wakes it: only the deadline or a signal
    wait_interruptible(&[&q], Some(deadline_ns), EINTR, || crate::time::monotonic_ns() >= deadline_ns).map(|_| ())
}

/// Save callee-saved registers on the current stack, store rsp in `*save`, load `load`,
/// pop the next thread's registers and return into it.
#[unsafe(naked)]
unsafe extern "C" fn switch(save: *mut u64, load: u64) {
    core::arch::naked_asm!(
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "mov [rdi], rsp",
        "mov rsp, rsi",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "ret",
    );
}

/// First code a new process runs in the kernel: finish the switch, restore its user
/// registers from the `SyscallFrame` at the top of its kernel stack and drop to ring 3.
#[unsafe(naked)]
unsafe extern "C" fn user_entry_trampoline() -> ! {
    core::arch::naked_asm!(
        "call {finish}",
        "pop rax", "pop rdi", "pop rsi", "pop rdx", "pop r10", "pop r8", "pop r9",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "pop r11", "pop rcx", "pop rsp",
        "sysretq",
        finish = sym finish_task_switch,
    );
}

/// First code an idle task runs.
#[unsafe(naked)]
unsafe extern "C" fn idle_entry() -> ! {
    core::arch::naked_asm!("call {main}", "ud2", main = sym idle_main);
}

/// Time spent halted in idle, and how many times (stats).
pub static IDLE_NS: AtomicU64 = AtomicU64::new(0);
pub static IDLE_HLTS: AtomicU64 = AtomicU64::new(0);

/// The idle loop: run whatever is runnable, else halt until an interrupt.
extern "C" fn idle_main() -> ! {
    finish_task_switch();
    loop {
        interrupts::disable();
        crate::softirq::run_pending(false); // deferred bottom halves first
        if has_runnable() {
            schedule(); // returns with interrupts still off
            continue;
        }
        crate::timer::tick_stop(); // tickless idle: only timers and devices wake us
        let t0 = crate::time::monotonic_ns();
        interrupts::enable_and_hlt(); // atomic `sti; hlt`: no wakeup slips in between
        IDLE_NS.fetch_add(crate::time::monotonic_ns() - t0, Ordering::Relaxed);
        IDLE_HLTS.fetch_add(1, Ordering::Relaxed);
    }
}

// ---------------- signals & exit ----------------

/// Deliver `sig` to every live user process matching `pred`.
/// Returns (processes matched, processes that will act on it). Kernel threads count as
/// matched but ignore every signal.
pub fn signal_where(sig: u8, pred: impl Fn(&Process) -> bool) -> (usize, usize) {
    with_sched(|s| {
        let targets: Vec<(Pid, bool)> = s.procs.values()
            .filter(|p| p.pid != 0 && p.kind != Kind::Idle && !matches!(p.state, State::Zombie(_) | State::Dead) && pred(p))
            .map(|p| (p.pid, p.is_user())).collect();
        let mut delivered = 0;
        for &(pid, user) in &targets {
            if user && s.send_signal(pid, sig) { delivered += 1; }
        }
        (targets.len(), delivered)
    })
}

pub fn kill(pid: Pid, sig: u8) -> bool { signal_where(sig, |p| p.pid == pid).0 > 0 }

/// Carry out default actions of pending signals (terminating the process if needed).
/// Returns true if a signal with a user handler is pending: blocking system calls must
/// then return EINTR so it can run.
pub fn check_signals() -> bool {
    crate::signal::check()
}

/// Turn the current process into a zombie and never return.
pub fn exit_current(wstatus: i32) -> ! {
    interrupts::disable();
    let (pid, space, fds) = with_sched(|s| {
        let cur = current_pid();
        assert!(cur != 0, "pid 0 tried to exit");
        let init = INIT_PID.load(Ordering::Relaxed);
        let new_parent = if init != cur && s.procs.contains_key(&init) { init } else { 0 };
        let orphans: Vec<(Pid, bool)> = s.procs.values().filter(|p| p.ppid == cur).map(|p| (p.pid, p.sig.stopped)).collect();
        for &(o, stopped) in &orphans {
            s.procs.get_mut(&o).unwrap().ppid = new_parent;
            // Orphaned stopped job: nobody is left to `fg` it (Linux: SIGHUP + SIGCONT).
            if stopped {
                s.send_signal(o, crate::signal::SIGHUP);
                s.send_signal(o, crate::signal::SIGCONT);
            }
        }
        if !orphans.is_empty() {
            if let Some(np) = s.procs.get(&new_parent) { let q = np.child_wq.clone(); s.defer_wake(&q); }
        }
        let p = s.procs.get_mut(&cur).unwrap();
        p.state = State::Zombie(wstatus);
        let fds = (core::mem::take(&mut p.fds), p.fs.take(), p.exe_path.take());
        p.sig.alarm = None;
        let (space, parent) = (p.space.take(), p.ppid);
        s.send_signal(parent, crate::signal::SIGCHLD);
        (cur, space, fds)
    });
    // Closing files and dropping dentries may wake tasks or do I/O: not under the
    // scheduler lock.
    drop(fds);
    if let Some(space) = space {
        memory::with(|m| {
            let (_, flags) = Cr3::read();
            unsafe { Cr3::write(m.kernel_l4, flags) };
            destroy_address_space(m, space.l4);
        });
    }
    serial_println!("[proc] pid {} exited, wstatus {:#x}", pid, wstatus);
    schedule(); // the parent is told in finish_task_switch, once we're off the CPU
    unreachable!("a zombie was scheduled");
}

/// Remove a zombie and return its wait status.
pub fn try_reap(pid: Pid) -> Option<i32> {
    with_sched(|s| match s.procs.get(&pid)? {
        p if p.on_cpu => None,
        p => match p.state {
            State::Zombie(st) => { s.procs.remove(&pid); Some(st) }
            _ => None,
        },
    })
}

/// Reap zombies whose parent is the kernel (orphans, and processes the kernel spawned
/// that nobody waits for).
pub fn reap_orphans(except: Pid) {
    with_sched(|s| {
        let dead: Vec<Pid> = s.procs.values()
            .filter(|p| p.ppid == 0 && p.pid != 0 && p.pid != except && !p.on_cpu && matches!(p.state, State::Zombie(_)))
            .map(|p| p.pid).collect();
        for pid in dead { s.procs.remove(&pid); }
    });
}

/// From a kernel task (pid 0, tests): wait for child `pid` to exit and reap it.
pub fn wait_blocking(pid: Pid) -> i32 {
    let wq = with_current(|p| p.child_wq.clone());
    let mut st = None;
    wq.wait_event(|| { st = try_reap(pid); st.is_some() });
    st.unwrap()
}

/// Wait until any child of the current task changes state (exit, stop, continue), or
/// `ms` pass.
pub fn wait_any_child_event(ms: u64) {
    let wq = with_current(|p| p.child_wq.clone());
    let me = current_pid();
    let ready = || with_sched(|s| s.procs.values().any(|c| c.ppid == me && c.pid != me && !c.on_cpu && matches!(c.state, State::Zombie(_))));
    wq.wait_event_timeout(ready, ms * 1_000_000);
}

/// wait4(): reap a child. `target`: -1/0 = any child, >0 = that pid, < -1 = that group.
pub const WNOHANG: u64 = 1;
pub const WUNTRACED: u64 = 2;
pub const WCONTINUED: u64 = 8;

/// Returns (pid, wait status, the child's CPU ticks); pid 0 with WNOHANG and nothing ready.
/// With WUNTRACED / WCONTINUED, stopped (status 0x7f | sig << 8) and continued (0xffff)
/// children are reported too, once each.
pub fn wait_child(target: i64, options: u64) -> Result<(Pid, i32, u64), i64> {
    let scan = || with_sched(|s| {
        let me = current_pid();
        let mut any = false;
        let mut zombie = None;
        for p in s.procs.values_mut() {
            let matches = p.pid != 0 && p.ppid == me && p.kind == Kind::User
                && (target <= 0 && target >= -1 || p.pid as i64 == target || (target < -1 && p.pgid as i64 == -target));
            if !matches { continue; }
            any = true;
            if let State::Zombie(st) = p.state {
                if !p.on_cpu { zombie = Some((p.pid, st, p.cpu_ticks)); break; }
                continue; // still switching away: finish_task_switch wakes us
            }
            if options & WUNTRACED != 0 {
                if let Some(sig) = p.sig.stop_report.take() { return Ok(Some((p.pid, 0x7f | (sig as i32) << 8, 0))); }
            }
            if options & WCONTINUED != 0 && p.sig.cont_report {
                p.sig.cont_report = false;
                return Ok(Some((p.pid, 0xffff, 0)));
            }
        }
        match zombie {
            Some((pid, st, t)) => { s.procs.remove(&pid); Ok(Some((pid, st, t))) }
            None if !any => Err(ECHILD),
            None => Ok(None),
        }
    });
    if options & WNOHANG != 0 { return scan().map(|r| r.unwrap_or((0, 0, 0))); }
    let wq = with_current(|p| p.child_wq.clone());
    let mut result = Ok(None);
    let r = wq.wait_event_interruptible(|| { result = scan(); !matches!(result, Ok(None)) });
    match (r, result) {
        (_, Ok(Some(v))) => Ok(v),
        (_, Err(e)) => Err(e),
        (Err(_), Ok(None)) => Err(ERESTARTSYS),
        (Ok(()), Ok(None)) => unreachable!(),
    }
}

// ---------------- creating processes ----------------

fn basename(path: &str) -> String { path.rsplit('/').next().unwrap_or(path).to_string() }

/// Start `path` as a new process (child of the caller), with stdin/out/err on the tty.
pub fn spawn(path: &str, argv: &[&str]) -> Result<Pid, i64> {
    let (exe, exe_path) = vfs::syscalls::read_executable(path)?;
    let tty = vfs::syscalls::open_console()?;
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let envp: Vec<String> = DEFAULT_ENV.iter().map(|s| s.to_string()).collect();
    let loaded = memory::with(|m| load_image(m, exe.bytes(), &argv, &envp)).map_err(|e| {
        serial_println!("[proc] spawn {}: {}", path, e);
        ENOEXEC
    })?;
    let mut frame = SyscallFrame::default();
    frame.rcx = loaded.entry;
    frame.r11 = 0x202; // RFLAGS: interrupts enabled
    frame.user_rsp = loaded.rsp;
    let mut kstack = KStack::new();
    let kernel_rsp = kstack.prepare(&frame);
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let stdio = Some(Fd { file: tty, cloexec: false });
    let fsc = FsContext::initial();
    with_sched(|s| {
        let mut p = Process::new(pid, current_pid(), basename(path), Kind::User, s.fx_init.clone());
        p.kernel_rsp = kernel_rsp;
        p.kstack = Some(kstack);
        p.space = Some(AddressSpace { l4: loaded.l4, brk_start: loaded.brk, brk: loaded.brk, mmap_next: MMAP_BASE });
        p.fds = vec![stdio.clone(), stdio.clone(), stdio];
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        p.exe_path = Some(exe_path);
        p.fs = Some(fsc);
        s.procs.insert(pid, Box::new(p));
        s.enqueue(pid);
    });
    serial_println!("[proc] spawned pid {} ({})", pid, path);
    Ok(pid)
}

/// fork(): duplicate the current process. The child returns 0 from the syscall.
pub fn fork(frame: &SyscallFrame) -> Result<Pid, i64> {
    let (ppid, l4, brk_start, brk, mmap_next, fds, fsc, pgid, mut sig, name, cmdline, exe, exe_path, umask) = with_current(|p| {
        let sp = p.space.as_ref().expect("fork from kernel thread");
        (p.pid, sp.l4, sp.brk_start, sp.brk, sp.mmap_next, p.fds.clone(), p.fs.clone(), p.pgid, p.sig.clone(),
         p.name.clone(), p.cmdline.clone(), p.exe.clone(), p.exe_path.clone(), p.umask)
    });
    sig.pending = 0;
    sig.alarm = None;
    sig.stopped = false;
    sig.stop_report = None;
    sig.cont_report = false;
    // On failure the clones above are dropped here, outside the scheduler lock.
    let child_l4 = memory::with(|m| clone_address_space(m, l4)).map_err(|_| ENOMEM)?;
    let mut fx = Box::new(FxArea([0; 512]));
    fxsave(&mut fx);
    let mut child_frame = *frame;
    child_frame.rax = 0;
    let mut kstack = KStack::new();
    let kernel_rsp = kstack.prepare(&child_frame);
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let mut p = Process::new(pid, ppid, name, Kind::User, fx);
    p.pgid = pgid;
    p.kernel_rsp = kernel_rsp;
    p.kstack = Some(kstack);
    p.space = Some(AddressSpace { l4: child_l4, brk_start, brk, mmap_next });
    p.fs_base = FsBase::read().as_u64();
    p.fds = fds; p.fs = fsc; p.sig = sig; p.cmdline = cmdline; p.exe = exe; p.exe_path = exe_path; p.umask = umask;
    with_sched(|s| { s.procs.insert(pid, Box::new(p)); s.enqueue(pid); });
    Ok(pid)
}

/// execve(): replace the current program. On success `frame` is rewritten so the
/// syscall "returns" to the new program's entry point.
pub fn execve(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>) -> Result<(), i64> {
    execve_depth(frame, path, argv, envp, 0)
}

fn execve_depth(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>, depth: u32) -> Result<(), i64> {
    let (exe, exe_path) = vfs::syscalls::read_executable(path)?;
    // "#!interpreter [arg]" scripts: run the interpreter with the script's path.
    if exe.bytes().starts_with(b"#!") {
        if depth > 3 { return Err(ELOOP); }
        let b = exe.bytes();
        let line = &b[2..b.iter().position(|&c| c == b'\n').unwrap_or(b.len()).min(256)];
        let line = core::str::from_utf8(line).map_err(|_| ENOEXEC)?.trim();
        let mut it = line.splitn(2, |c: char| c == ' ' || c == '\t');
        let interp = it.next().filter(|s| !s.is_empty()).ok_or(ENOEXEC)?.to_string();
        let mut new_argv = alloc::vec![interp.clone()];
        if let Some(arg) = it.next().map(|a| a.trim()).filter(|a| !a.is_empty()) { new_argv.push(arg.to_string()); }
        new_argv.push(path.to_string());
        new_argv.extend(argv.into_iter().skip(1));
        return execve_depth(frame, &interp, new_argv, envp, depth + 1);
    }
    let loaded = memory::with(|m| load_image(m, exe.bytes(), &argv, &envp)).map_err(|e| {
        serial_println!("[proc] execve {}: {}", path, e);
        ENOEXEC
    })?;
    // Point of no return: the old program is gone.
    let (old, fx_init, _closed, _old_exe) = with_sched(|s| {
        let fx_init = s.fx_init.clone();
        let c = current_pid();
        let p = s.procs.get_mut(&c).unwrap();
        p.name = basename(path);
        p.sig.exec_reset();
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        let old_exe = p.exe_path.replace(exe_path);
        let mut closed = Vec::new(); // dropped after the lock: closing may wake tasks
        for fd in p.fds.iter_mut() {
            if fd.as_ref().is_some_and(|f| f.cloexec) { closed.push(fd.take()); }
        }
        let old = p.space.replace(AddressSpace { l4: loaded.l4, brk_start: loaded.brk, brk: loaded.brk, mmap_next: MMAP_BASE });
        (old, fx_init, closed, old_exe)
    });
    memory::with(|m| {
        let (_, flags) = Cr3::read();
        unsafe { Cr3::write(loaded.l4, flags) };
        if let Some(o) = old { destroy_address_space(m, o.l4); }
    });
    FsBase::write(VirtAddr::new(0));
    fxrstor(&fx_init);
    *frame = SyscallFrame::default();
    frame.rcx = loaded.entry;
    frame.r11 = 0x202;
    frame.user_rsp = loaded.rsp;
    Ok(())
}

/// (pid, ppid, pgid, state, name) for /proc/ps.
pub fn ps() -> Vec<(Pid, Pid, Pid, char, String)> {
    procs_info().into_iter().map(|p| (p.pid, p.ppid, p.pgid, p.state, p.name)).collect()
}

/// Live user processes (kernel threads not counted).
pub fn process_count() -> usize { with_sched(|s| s.procs.values().filter(|p| p.is_user()).count()) }

pub fn frames_in_use() -> u64 { memory::with(|m| m.frames.in_use()) }

// ---------------- address spaces ----------------

fn page_flags(elf_flags: u32) -> F {
    let mut f = F::PRESENT | F::USER_ACCESSIBLE;
    if elf_flags & PF_W != 0 { f |= F::WRITABLE; }
    if elf_flags & PF_X == 0 { f |= F::NO_EXECUTE; }
    f
}

const USER_TABLE_FLAGS: F = F::PRESENT.union(F::WRITABLE).union(F::USER_ACCESSIBLE);

/// Map `[start, end)` with zeroed frames. Already-mapped pages get the union of permissions.
pub fn map_user_range(m: &mut Memory, l4: PhysFrame, start: u64, end: u64, flags: F) -> Result<(), &'static str> {
    if start < USER_START || end > USER_END || start >= end { return Err("range outside user space"); }
    let mut mapper = unsafe { memory::mapper_for(l4, m.phys_offset) };
    let first = Page::<Size4KiB>::containing_address(VirtAddr::new(start));
    let last = Page::<Size4KiB>::containing_address(VirtAddr::new(end - 1));
    for page in Page::range_inclusive(first, last) {
        match mapper.translate(page.start_address()) {
            TranslateResult::Mapped { flags: old, .. } => {
                let mut merged = old | flags;
                // A copy-on-write page stays read-only; the first write fault copies it.
                if old.contains(COW) { merged.remove(F::WRITABLE); }
                if !(old.contains(F::NO_EXECUTE) && flags.contains(F::NO_EXECUTE)) { merged.remove(F::NO_EXECUTE); }
                unsafe { mapper.update_flags(page, merged).map_err(|_| "update_flags failed")?.flush() };
            }
            _ => {
                let frame = m.alloc_anon_frame().ok_or("out of physical memory")?;
                unsafe {
                    mapper.map_to_with_table_flags(page, frame, flags, USER_TABLE_FLAGS, &mut m.frames)
                        .map_err(|_| "map_to failed")?.flush()
                };
            }
        }
    }
    Ok(())
}

/// Unmap `[start, end)` (page aligned), dropping a reference to every frame (freed when
/// it was the last one, see `Memory::release_frame`). Page tables left empty are freed
/// too, so a long-lived process that maps and unmaps at ever new addresses doesn't
/// accumulate them. (The process's PML3 itself lives until the address space dies.)
pub fn unmap_user_range(m: &mut Memory, l4: PhysFrame, start: u64, end: u64) {
    let start = start.max(USER_START) & !0xFFF;
    let end = end.min(USER_END);
    let active = Cr3::read().0 == l4;
    let l3 = table(m, table(m, l4)[0].frame().expect("process PML4 has no slot 0"));
    let mut va = start;
    while va < end {
        let (i3, i2) = ((va >> 30) as usize & 511, (va >> 21) as usize & 511);
        let next_2m = ((va >> 21) + 1) << 21;
        let Ok(l2f) = l3[i3].frame() else { va = ((va >> 30) + 1) << 30; continue };
        let l2 = table(m, l2f);
        if let Ok(l1f) = l2[i2].frame() {
            let l1 = table(m, l1f);
            let stop = end.min(next_2m);
            let mut p = va;
            while p < stop {
                let e = &mut l1[(p >> 12) as usize & 511];
                if let Ok(f) = e.frame() {
                    e.set_unused();
                    if active { x86_64::instructions::tlb::flush(VirtAddr::new(p)); }
                    m.release_frame(f);
                }
                p += 4096;
            }
            if l1.iter().all(|e| e.is_unused()) {
                l2[i2].set_unused();
                unsafe { m.frames.deallocate_frame(l1f) };
            }
        }
        if l2.iter().all(|e| e.is_unused()) {
            l3[i3].set_unused();
            unsafe { m.frames.deallocate_frame(l2f) };
        }
        va = next_2m;
    }
    // Freed page tables may still sit in the paging-structure caches.
    if active { x86_64::instructions::tlb::flush_all(); }
}

fn copy_into(m: &Memory, mapper: &impl Translate, mut vaddr: u64, mut data: &[u8]) -> Result<(), &'static str> {
    while !data.is_empty() {
        let phys = mapper.translate_addr(VirtAddr::new(vaddr)).ok_or("copy to unmapped page")?;
        let n = ((4096 - (vaddr % 4096)) as usize).min(data.len());
        unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), m.phys_to_virt(phys).as_mut_ptr::<u8>(), n) };
        vaddr += n as u64;
        data = &data[n..];
    }
    Ok(())
}

fn table<'a>(m: &Memory, f: PhysFrame) -> &'a mut PageTable {
    unsafe { &mut *m.phys_to_virt(f.start_address()).as_mut_ptr::<PageTable>() }
}

fn new_address_space(m: &mut Memory) -> Result<PhysFrame, &'static str> {
    let l4 = m.alloc_zeroed_frame().ok_or("out of physical memory")?;
    let Some(l3) = m.alloc_zeroed_frame() else {
        unsafe { m.frames.deallocate_frame(l4) };
        return Err("out of physical memory");
    };
    let kernel_l4 = table(m, m.kernel_l4);
    assert!(kernel_l4[0].is_unused(), "the kernel maps something in PML4[0] (user space)");
    let new_l4 = table(m, l4);
    for i in 1..512 { new_l4[i] = kernel_l4[i].clone(); }
    new_l4[0].set_frame(l3, USER_TABLE_FLAGS);
    Ok(l4)
}

pub fn destroy_address_space(m: &mut Memory, l4: PhysFrame) {
    let l3f = table(m, l4)[0].frame().expect("process PML4 has no slot 0");
    for e3 in table(m, l3f).iter().skip(1) {
        let Ok(l2f) = e3.frame() else { continue };
        for e2 in table(m, l2f).iter() {
            let Ok(l1f) = e2.frame() else { continue };
            for e1 in table(m, l1f).iter() {
                if let Ok(f) = e1.frame() { m.release_frame(f); }
            }
            unsafe { m.frames.deallocate_frame(l1f) };
        }
        unsafe { m.frames.deallocate_frame(l2f) };
    }
    unsafe {
        m.frames.deallocate_frame(l3f);
        m.frames.deallocate_frame(l4);
    }
}

/// PTE bit (one of the bits the CPU ignores) marking a page that is writable in
/// principle but currently shared read-only with another address space.
pub const COW: F = F::BIT_9;

/// fork's address-space copy, copy-on-write: the child gets new page tables pointing at
/// the parent's frames. Writable pages become read-only + `COW` in *both* spaces; the
/// first write by either side faults and `resolve_cow` gives the writer a private copy.
/// Read-only pages (code, rodata) are simply shared.
fn clone_address_space(m: &mut Memory, src: PhysFrame) -> Result<PhysFrame, &'static str> {
    let dst = new_address_space(m)?;
    let mut mapper = unsafe { memory::mapper_for(dst, m.phys_offset) };
    let src_l3 = table(m, table(m, src)[0].frame().unwrap());
    let keep = F::PRESENT | F::WRITABLE | F::USER_ACCESSIBLE | F::NO_EXECUTE | COW;
    for (i3, e3) in src_l3.iter().enumerate().skip(1) {
        let Ok(l2f) = e3.frame() else { continue };
        for (i2, e2) in table(m, l2f).iter().enumerate() {
            let Ok(l1f) = e2.frame() else { continue };
            for (i1, e1) in table(m, l1f).iter_mut().enumerate() {
                let Ok(frame) = e1.frame() else { continue };
                let mut flags = e1.flags() & keep;
                if flags.contains(F::WRITABLE) {
                    flags.remove(F::WRITABLE);
                    flags.insert(COW);
                    e1.set_flags(e1.flags() - F::WRITABLE | COW);
                }
                let vaddr = ((i3 as u64) << 30) | ((i2 as u64) << 21) | ((i1 as u64) << 12);
                let page = Page::<Size4KiB>::containing_address(VirtAddr::new(vaddr));
                let mapped = unsafe { mapper.map_to_with_table_flags(page, frame, flags, USER_TABLE_FLAGS, &mut m.frames) };
                match mapped {
                    Ok(f) => { f.ignore(); m.share_frame(frame); }
                    Err(_) => { destroy_address_space(m, dst); return Err("out of physical memory"); }
                }
            }
        }
    }
    // The source's PTEs lost WRITABLE: drop stale TLB entries if it's the active space.
    if Cr3::read().0 == src { x86_64::instructions::tlb::flush_all(); }
    Ok(dst)
}

/// Handle a write to a copy-on-write page of the address space `l4`. Returns false if
/// `addr` isn't a COW page (a genuine protection fault).
pub fn resolve_cow(m: &mut Memory, l4: PhysFrame, addr: u64) -> bool {
    if !(USER_START..USER_END).contains(&addr) { return false; }
    let mut mapper = unsafe { memory::mapper_for(l4, m.phys_offset) };
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(addr));
    let TranslateResult::Mapped { frame, flags, .. } = mapper.translate(page.start_address()) else { return false };
    if !flags.contains(COW) { return false; }
    let old = PhysFrame::<Size4KiB>::containing_address(frame.start_address());
    let new_flags = (flags - COW) | F::WRITABLE;
    if m.is_shared(old) {
        let Some(new) = m.frames.allocate_frame() else { return false };
        let np = crate::page::page(new.start_address());
        np.set(crate::page::PG_ANON);
        np.mapcount.store(1, core::sync::atomic::Ordering::Relaxed);
        unsafe {
            core::ptr::copy_nonoverlapping(
                m.phys_to_virt(old.start_address()).as_ptr::<u8>(),
                m.phys_to_virt(new.start_address()).as_mut_ptr::<u8>(), 4096);
            let Ok((_, f)) = mapper.unmap(page) else { return false };
            f.ignore();
            mapper.map_to_with_table_flags(page, new, new_flags, USER_TABLE_FLAGS, &mut m.frames)
                .expect("remap after unmap").ignore();
        }
        m.release_frame(old);
    } else {
        // Every other sharer already copied or exited: the frame is ours alone.
        crate::page::page(old.start_address()).clear(crate::page::PG_COW);
        unsafe { mapper.update_flags(page, new_flags).expect("update_flags").ignore() };
    }
    if Cr3::read().0 == l4 { x86_64::instructions::tlb::flush(page.start_address()); }
    true
}

/// Resolve a COW write fault at `addr` in the current process.
pub fn handle_cow_fault(addr: u64) -> bool {
    let l4 = Cr3::read().0;
    memory::with(|m| resolve_cow(m, l4, addr))
}

pub struct Loaded { pub l4: PhysFrame, pub brk: u64, pub entry: u64, pub rsp: u64 }

/// Build a fresh address space containing the ELF image and an initial stack.
pub fn load_image(m: &mut Memory, image: &[u8], argv: &[String], envp: &[String]) -> Result<Loaded, &'static str> {
    let e = elf::parse(image)?;
    let l4 = new_address_space(m)?;
    let result = (|| {
        let mut top = 0u64;
        for h in e.loads() {
            let end = h.vaddr.checked_add(h.memsz).ok_or("segment overflows")?;
            if h.vaddr < USER_START || end > USER_END { return Err("segment outside user space (link at 0x4040_0000)"); }
            if h.memsz == 0 { continue; }
            map_user_range(m, l4, h.vaddr, end, page_flags(h.flags))?;
            let mapper = unsafe { memory::mapper_for(l4, m.phys_offset) };
            copy_into(m, &mapper, h.vaddr, &image[h.offset as usize..(h.offset + h.filesz) as usize])?;
            top = top.max(end);
        }
        if !(USER_START..USER_END).contains(&e.entry) { return Err("entry point outside user space"); }
        map_user_range(m, l4, STACK_TOP - STACK_SIZE, STACK_TOP, F::PRESENT | F::WRITABLE | F::USER_ACCESSIBLE | F::NO_EXECUTE)?;
        let rsp = build_stack(m, l4, &e, argv, envp)?;
        Ok(((top + 0xFFF) & !0xFFF, rsp))
    })();
    match result {
        Ok((brk, rsp)) => Ok(Loaded { l4, brk, entry: e.entry, rsp }),
        Err(err) => { destroy_address_space(m, l4); Err(err) }
    }
}

/// System V / Linux process entry stack:
///   rsp -> argc, argv[], NULL, envp[], NULL, auxv pairs..., AT_NULL
fn build_stack(m: &Memory, l4: PhysFrame, e: &elf::Elf, argv: &[String], envp: &[String]) -> Result<u64, &'static str> {
    if argv.len() + envp.len() > 512 { return Err("too many arguments"); }
    let mapper = unsafe { memory::mapper_for(l4, m.phys_offset) };
    let mut sp = STACK_TOP;
    let mut push = |bytes: &[u8]| -> Result<u64, &'static str> {
        if STACK_TOP - sp + bytes.len() as u64 > STACK_SIZE / 2 { return Err("arguments too large"); }
        sp -= bytes.len() as u64;
        copy_into(m, &mapper, sp, bytes)?;
        Ok(sp)
    };
    let push_str = |s: &str, push: &mut dyn FnMut(&[u8]) -> Result<u64, &'static str>| {
        push(&[0])?;
        push(s.as_bytes())
    };
    let mut argv_ptrs = Vec::new();
    for a in argv { argv_ptrs.push(push_str(a, &mut push)?); }
    let mut envp_ptrs = Vec::new();
    for v in envp { envp_ptrs.push(push_str(v, &mut push)?); }
    let platform = push_str("x86_64", &mut push)?;
    let mut rnd = [0u8; 16];
    for c in rnd.chunks_mut(8) { c.copy_from_slice(&syscall::rand_u64().to_le_bytes()); }
    let random = push(&rnd)?;

    let mut words: Vec<u64> = vec![argv.len() as u64];
    words.extend(&argv_ptrs);
    words.push(0);
    words.extend(&envp_ptrs);
    words.push(0);
    words.extend([
        3, e.phdr_vaddr().unwrap_or(0), // AT_PHDR
        4, e.phentsize as u64,          // AT_PHENT
        5, e.phnum as u64,              // AT_PHNUM
        6, 4096,                        // AT_PAGESZ
        9, e.entry,                     // AT_ENTRY
        11, 0, 12, 0, 13, 0, 14, 0,     // AT_UID, AT_EUID, AT_GID, AT_EGID
        23, 0,                          // AT_SECURE
        25, random,                     // AT_RANDOM
        15, platform,                   // AT_PLATFORM
        0, 0,                           // AT_NULL
    ]);
    sp &= !0xF;
    if words.len() % 2 == 1 { sp -= 8; }
    sp -= words.len() as u64 * 8;
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    copy_into(m, &mapper, sp, &bytes)?;
    Ok(sp)
}
