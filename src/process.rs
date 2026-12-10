//! Tasks (user processes and kernel threads) and the scheduler.
//!
//! Every task has its own kernel stack; the kernel switches between tasks by switching
//! kernel stacks (`switch`). The kernel is not preemptible: kernel code only gives up the
//! CPU by sleeping (`schedule` after marking itself not running). User code is preempted
//! on the way back to user mode: the timer tick (timeslice) and wakeups set the per-CPU
//! `need_resched` flag, acted on when an interrupt returns to ring 3.
//!
//! Scheduling: one FIFO run queue of runnable tasks (round robin), shared by every CPU
//! (under `SCHED`). The task on a CPU is not on the run queue. A task may be pinned to
//! one CPU (`affinity`: per-CPU kernel threads); other CPUs pass it over. Queuing a task
//! kicks a CPU to run it (`smp::kick_resched`): an idle CPU if there is one (preferring
//! the one it last ran on), else the current CPU, whose user task is then preempted on
//! its way back to user mode; a CPU that schedules takes the oldest runnable task.
//! A task switching away is still `on_cpu` until the next task has finished the
//! switch (`finish_task_switch`), and no other CPU picks it before that. A task that sleeps sets its state (`Interruptible`,
//! `Uninterruptible`, `Stopped`) and calls `schedule`; waking (`wake_up_process`, signal
//! delivery) sets it back to `Running` and queues it. When nothing is runnable the CPU's
//! idle task runs `sti; hlt`. Sleeping always goes through `sync::WaitQueue`, which
//! registers before checking the condition, so wakeups can't be lost.
//!
//! Pid 0 is the boot thread, an ordinary kernel task: it parents the first shell and
//! reaps orphans. The idle task of each CPU is a hidden task (`Kind::Idle`).
//!
//! Address space layout (per process):
//!   0x0000_0000..0x0001_0000      first 64 KiB: unmapped (null-pointer guard, Linux's
//!                                 vm.mmap_min_addr)
//!   0x0001_0000..0x80_0000_0000   user space, private to the process (~512 GiB)
//!     0x40_0000                   non-PIE glibc programs are linked here (e.g. nvidia-smi)
//!     0x4040_0000                 our programs are linked here (< 2 GiB for the small code model)
//!     after the program           brk heap ([heap] VMA)
//!     0x10_0000_0000              mmap() region (gaps found first-fit above it)
//!     0x7F_FFFF_F000              top of the user stack (guard page above): a VMA of
//!                                 128 KiB that grows down on faults, up to 8 MiB
//!   Everything is described by VMAs (`crate::mm`) and faulted in on demand.
//!   higher half                   physical memory map, heap, kernel stacks (shared)
//!
//! Each process has its own PML4 and its own PML3 for slot 0 (entries 1..512 belong to the
//! process; entry 0 stays empty). The kernel lives entirely in the higher half.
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
use x86_64::registers::model_specific::FsBase;
use x86_64::structures::paging::{
    PageTableFlags as F, PhysFrame,
};
use x86_64::VirtAddr;

/// The lowest user address, Linux's default vm.mmap_min_addr: pages below it stay
/// unmapped so null-pointer dereferences fault. Non-PIE programs (glibc's default link
/// address is 0x40_0000) load above it.
pub const USER_START: u64 = 0x1_0000;
pub const USER_END: u64 = 1 << 39;
pub const STACK_TOP: u64 = USER_END - 0x1000;
pub const STACK_SIZE: u64 = 256 * 1024;
pub const MMAP_BASE: u64 = 0x10_0000_0000;
pub const KSTACK_SIZE: usize = 64 * 1024;

pub const SIGINT: u8 = 2;
pub const SIGILL: u8 = 4;
pub const SIGBUS: u8 = 7;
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
    /// The CPU it runs on or last ran on.
    pub cpu: usize,
    /// Only ever run on this CPU (per-CPU kernel threads, idle tasks).
    pub affinity: Option<usize>,
    /// Where it last went to sleep (/proc/<pid>/wchan, hung-task dumps).
    pub wchan: Option<&'static core::panic::Location<'static>>,
    kernel_rsp: u64,
    kstack: Option<KStack>,
    /// The address space (user processes). Taken out (never dropped) under SCHED:
    /// dropping the last reference unmaps everything, which may do I/O.
    pub space: Option<crate::mm::MmRef>,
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
    /// Log this process's syscalls (see `syscall::strace`): set by execve when the
    /// environment has RUSTOS_STRACE=1, inherited by fork.
    pub strace: bool,
}

impl Process {
    /// A task with nothing in it yet.
    fn new(pid: Pid, ppid: Pid, name: String, kind: Kind, fx: Box<FxArea>) -> Process {
        Process {
            pid, ppid, pgid: pid, name, state: State::Running, kind, on_rq: false, on_cpu: false, cpu: 0, affinity: None, wchan: None,
            kernel_rsp: 0, kstack: None, space: None, fs_base: 0, fx,
            fds: Vec::new(), fs: None, exe_path: None,
            sig: if kind == Kind::User { crate::signal::SigState::new() } else { crate::signal::SigState::ignore_all() },
            cmdline: Vec::new(), exe: String::new(), cpu_ticks: 0,
            start_tick: crate::task::timer::ticks(), umask: 0o022, child_wq: WaitQueue::new_arc(), sleep_timer: None, kthread: None,
            strace: false,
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
    pub cmdline: Vec<u8>, pub exe: String, pub cpu_ticks: u64, pub start_tick: u64,
    /// Resident and total virtual memory.
    pub mem_kb: u64, pub vm_kb: u64,
    pub kernel_thread: bool,
    /// The CPU it runs or last ran on.
    pub cpu: usize,
}

pub fn proc_info(pid: Pid) -> Option<ProcInfo> { procs_info().into_iter().find(|p| p.pid == pid) }

/// Every task but the idle tasks (kernel threads included, like Linux's ps shows them).
pub fn procs_info() -> Vec<ProcInfo> {
    with_sched(|s| {
        s.procs.values().filter(|p| p.kind != Kind::Idle).map(|p| ProcInfo {
            pid: p.pid, ppid: p.ppid, pgid: p.pgid, state: state_char(p),
            name: p.name.clone(), cmdline: p.cmdline.clone(), exe: p.exe.clone(),
            cpu_ticks: p.cpu_ticks, start_tick: p.start_tick,
            mem_kb: p.space.as_ref().map(|sp| sp.rss.load(Ordering::Relaxed) * 4).unwrap_or(0),
            vm_kb: p.space.as_ref().map(|sp| sp.total_vm.load(Ordering::Relaxed) * 4).unwrap_or(0),
            kernel_thread: p.kind != Kind::User,
            cpu: p.cpu,
        }).collect()
    })
}

/// From the timer tick: charge it to whoever is running.
pub fn tick() {
    let mut g = SCHED.lock();
    let Some(s) = g.as_mut() else { return };
    let c = this_cpu().current.load(Ordering::Relaxed);
    if let Some(p) = s.procs.get_mut(&c) {
        if p.kind != Kind::Idle { p.cpu_ticks += 1; this_cpu().busy_ticks.fetch_add(1, Ordering::Relaxed); }
    }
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

/// Print every task, its state, CPU and where it sleeps (from the NMI handler: the
/// scheduler lock is only tried, never waited for).
pub fn dump_tasks() {
    let Some(g) = SCHED.try_lock() else { serial_println!("[tasks] scheduler lock busy"); return };
    let Some(s) = g.as_ref() else { return };
    for p in s.procs.values() {
        serial_println!("[tasks] pid {:>3} {:<14} {} cpu {} on_cpu {} on_rq {} wchan {}", p.pid, p.name, state_char(p),
            p.cpu, p.on_cpu as u8, p.on_rq as u8, p.wchan.map(|l| alloc::format!("{}:{}", l.file(), l.line())).unwrap_or_default());
        if matches!(p.state, State::Uninterruptible | State::Interruptible) {
            for (i, f) in p.fds.iter().enumerate() {
                let Some(f) = f else { continue };
                let (locked, owner, waiters) = f.file.inode.lock.debug_state();
                serial_println!("[tasks]     fd {} inode {:#x} lock: locked {} owner {} waiters {:?}", i,
                    alloc::sync::Arc::as_ptr(&f.file.inode) as usize, locked, owner as i64, waiters);
            }
        }
    }
    serial_println!("[tasks] run queue {:?}", s.rq);
}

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

    /// Put a Running task on the run queue unless it is on a CPU or already queued, and
    /// kick a CPU to run it.
    fn enqueue(&mut self, pid: Pid) {
        let p = self.procs.get_mut(&pid).unwrap();
        if p.on_rq || p.on_cpu || p.kind == Kind::Idle { return; }
        p.on_rq = true;
        let (pin, last) = (p.affinity, p.cpu);
        self.rq.push_back(pid);
        crate::smp::kick_resched(Self::cpu_for(pin, last));
    }

        /// The CPU that should pick up a task just queued.
    fn cpu_for(pin: Option<usize>, last: usize) -> usize {
        if let Some(c) = pin { return c; }
        let me = percpu::cpu_id();
        let idle = |c: usize| percpu::is_online(c) && percpu::cpu(c).current.load(Ordering::Relaxed) == idle_pid(c);
        if idle(last) { return last; }
        if idle(me) { return me; }
        percpu::online_cpus().find(|&c| idle(c)).unwrap_or(me)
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
        // Running user code on another CPU: make it look at its signals now.
        if p.on_cpu && p.state == State::Running && queued { crate::smp::kick_signals(p.cpu); }
        if wake { p.state = State::Running; self.enqueue(pid); }
        if continued {
            // WCONTINUED report for the parent.
            if let Some(pp) = self.procs.get(&parent) { let q = pp.child_wq.clone(); self.defer_wake(&q); }
        }
        queued
    }

    /// The next task to run on this CPU: the oldest runnable task it may run, else idle.
    fn pick_next(&mut self, prev: Pid) -> Pid {
        let me = percpu::cpu_id();
        for _ in 0..self.rq.len() {
            let Some(pid) = self.rq.pop_front() else { break };
            let Some(p) = self.procs.get_mut(&pid) else { continue };
            p.on_rq = false;
            if p.state != State::Running { continue; }
            // Still switching away on another CPU, or pinned elsewhere: leave it queued.
            if (p.on_cpu && pid != prev) || p.affinity.is_some_and(|c| c != me) {
                p.on_rq = true;
                self.rq.push_back(pid);
                continue;
            }
            return pid;
        }
        idle_pid(me)
    }

    /// Is there a queued task this CPU may run?
    pub fn has_runnable(&self) -> bool {
        let me = percpu::cpu_id();
        self.rq.iter().any(|pid| self.procs.get(pid).is_some_and(|p| p.affinity.is_none_or(|c| c == me)))
    }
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
    idle.affinity = Some(cpu);
    idle.cpu = cpu;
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
    crate::smp::start_aps();
    crate::kthread::init();
    // Periodic page-cache writeback (a kernel thread, so it needs the scheduler).
    crate::vfs::pagecache::start_flusher();
}

/// CPU `cpu`'s idle task, made before the CPU is started; the CPU boots on its stack
/// (returns the stack top) and is running it from then on.
pub(crate) fn create_idle(cpu: usize) -> u64 {
    let ipid = idle_pid(cpu);
    with_sched(|s| {
        if let Some(p) = s.procs.get(&ipid) { return p.kstack.as_ref().unwrap().top(); }
        let mut idle = Process::new(ipid, 0, alloc::format!("idle/{}", cpu), Kind::Idle, s.fx_init.clone());
        idle.on_cpu = true;
        idle.cpu = cpu;
        idle.affinity = Some(cpu);
        let ks = KStack::new();
        let top = ks.top();
        idle.kstack = Some(ks);
        s.procs.insert(ipid, Box::new(idle));
        top
    })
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
            n.cpu = percpu::cpu_id();
            fxrstor(&n.fx);
            FsBase::write(VirtAddr::new(n.fs_base));
            let l4 = n.space.as_ref().map(|sp| sp.l4).unwrap_or(kernel_l4);
            crate::tlb::load_cr3(l4);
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
pub(crate) fn spawn_kernel(name: &str, entry: u64, arg: u64, info: Arc<crate::kthread::KthreadInfo>, affinity: Option<usize>) -> Pid {
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let mut ks = KStack::new();
    let rsp = ks.prepare_kernel(entry, arg);
    with_sched(|s| {
        let mut p = Process::new(pid, 0, name.to_string(), Kind::Kernel, s.fx_init.clone());
        p.pgid = 0;
        p.kernel_rsp = rsp;
        p.kstack = Some(ks);
        p.kthread = Some(info);
        p.affinity = affinity;
        if let Some(c) = affinity { p.cpu = c; }
        s.procs.insert(pid, Box::new(p));
        s.enqueue(pid);
    });
    pid
}

// ---------------- sleeping (the interface sync::waitqueue uses) ----------------

/// Mark the current task sleeping (on a wait queue it has just joined). A deadline is
/// enforced by the caller's timer (`wait_on`), not here.
pub fn prepare_sleep(interruptible: bool, at: &'static core::panic::Location<'static>) {
    let c = current_pid();
    with_sched(|s| {
        let p = s.procs.get_mut(&c).unwrap();
        p.wchan = Some(at);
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

/// The boot CPU's idle task starts here (switched to like any task).
extern "C" fn idle_main() -> ! {
    finish_task_switch();
    idle_loop()
}

/// The idle loop: run whatever is runnable, else halt until an interrupt. The other
/// CPUs enter it directly from `smp::ap_entry`.
pub(crate) fn idle_loop() -> ! {
    let cpu = this_cpu();
    loop {
        interrupts::disable();
        // Cleared before looking at the run queue: a task queued after the look kicks
        // us with an IPI (smp::kick_resched only skips the IPI while this is set).
        cpu.need_resched.store(false, Ordering::SeqCst);
        crate::softirq::run_pending(false); // deferred bottom halves first
        if has_runnable() {
            schedule(); // returns with interrupts still off
            continue;
        }
        crate::timer::tick_stop(); // tickless idle: only timers and devices wake us
        let t0 = crate::time::monotonic_ns();
        interrupts::enable_and_hlt(); // atomic `sti; hlt`: no wakeup slips in between
        let dt = crate::time::monotonic_ns() - t0;
        IDLE_NS.fetch_add(dt, Ordering::Relaxed);
        cpu.idle_ns.fetch_add(dt, Ordering::Relaxed);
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
    // The address space first, while this is still an ordinary task: unmapping may
    // sleep (dirty shared pages, closing mapped files).
    if let Some(mm) = with_current(|p| p.space.take()) {
        let k = memory::with(|m| m.kernel_l4);
        crate::tlb::load_cr3(k);
        drop(mm);
    }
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
    // (The address space went above; `space` is None unless something raced.)
    // Closing files and dropping dentries may wake tasks or do I/O: not under the
    // scheduler lock.
    drop(fds);
    drop(space);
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
pub fn spawn(path: &str, argv: &[&str]) -> Result<Pid, i64> { spawn_inner(path, argv, false) }

/// `spawn`, as the terminal's foreground process group *before* it first runs (with
/// several CPUs it may start at once elsewhere, and a background read of the tty would
/// stop it with SIGTTIN).
pub fn spawn_foreground(path: &str, argv: &[&str]) -> Result<Pid, i64> { spawn_inner(path, argv, true) }

fn spawn_inner(path: &str, argv: &[&str], foreground: bool) -> Result<Pid, i64> {
    let (exe, exe_path) = vfs::syscalls::open_executable(path)?;
    let tty = vfs::syscalls::open_console()?;
    let argv: Vec<String> = argv.iter().map(|s| s.to_string()).collect();
    let envp: Vec<String> = DEFAULT_ENV.iter().map(|s| s.to_string()).collect();
    let loaded = crate::mm::exec::load(&exe, path, &argv, &envp).map_err(|e| {
        serial_println!("[proc] spawn {}: {}", path, e);
        e.errno
    })?;
    drop(exe);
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
        p.space = Some(loaded.mm);
        p.fds = vec![stdio.clone(), stdio.clone(), stdio];
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        p.exe_path = Some(exe_path);
        p.fs = Some(fsc);
        s.procs.insert(pid, Box::new(p));
        if !foreground { s.enqueue(pid); }
    });
    if foreground {
        crate::tty::set_foreground(pid);
        with_sched(|s| s.enqueue(pid));
    }
    serial_println!("[proc] spawned pid {} ({})", pid, path);
    Ok(pid)
}

/// fork(): duplicate the current process. The child returns 0 from the syscall.
pub fn fork(frame: &SyscallFrame) -> Result<Pid, i64> {
    let (ppid, parent_mm, fds, fsc, pgid, mut sig, name, cmdline, exe, exe_path, umask, strace) = with_current(|p| {
        let sp = p.space.clone().expect("fork from kernel thread");
        (p.pid, sp, p.fds.clone(), p.fs.clone(), p.pgid, p.sig.clone(),
         p.name.clone(), p.cmdline.clone(), p.exe.clone(), p.exe_path.clone(), p.umask, p.strace)
    });
    sig.pending = 0;
    sig.alarm = None;
    sig.stopped = false;
    sig.stop_report = None;
    sig.cont_report = false;
    // On failure the clones above are dropped here, outside the scheduler lock.
    let child_mm = crate::mm::fork_mm(&parent_mm)?;
    drop(parent_mm);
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
    p.space = Some(child_mm);
    p.fs_base = FsBase::read().as_u64();
    p.fds = fds; p.fs = fsc; p.sig = sig; p.cmdline = cmdline; p.exe = exe; p.exe_path = exe_path; p.umask = umask;
    p.strace = strace;
    with_sched(|s| { s.procs.insert(pid, Box::new(p)); s.enqueue(pid); });
    Ok(pid)
}

/// execve(): replace the current program. On success `frame` is rewritten so the
/// syscall "returns" to the new program's entry point.
pub fn execve(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>) -> Result<(), i64> {
    execve_depth(frame, path, argv, envp, 0)
}

fn execve_depth(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>, depth: u32) -> Result<(), i64> {
    let (exe, exe_path) = vfs::syscalls::open_executable(path)?;
    let mut head = [0u8; 258];
    let n = exe.pread(&mut head, 0)?;
    // "#!interpreter [arg]" scripts: run the interpreter with the script's path.
    if head[..n].starts_with(b"#!") {
        if depth > 3 { return Err(ELOOP); }
        let b = &head[..n];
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
    let loaded = crate::mm::exec::load(&exe, path, &argv, &envp).map_err(|e| {
        serial_println!("[proc] execve {}: {}", path, e);
        e.errno
    })?;
    drop(exe);
    let strace = envp.iter().any(|e| e == "RUSTOS_STRACE=1");
    if strace { syscall::STRACE_USED.store(true, Ordering::Relaxed); }
    let new_l4 = loaded.mm.l4;
    // Point of no return: the old program is gone.
    let (old, fx_init, _closed, _old_exe) = with_sched(|s| {
        let fx_init = s.fx_init.clone();
        let c = current_pid();
        let p = s.procs.get_mut(&c).unwrap();
        p.name = basename(path);
        p.strace |= strace;
        p.sig.exec_reset();
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        let old_exe = p.exe_path.replace(exe_path);
        let mut closed = Vec::new(); // dropped after the lock: closing may wake tasks
        for fd in p.fds.iter_mut() {
            if fd.as_ref().is_some_and(|f| f.cloexec) { closed.push(fd.take()); }
        }
        let old = p.space.replace(loaded.mm);
        (old, fx_init, closed, old_exe)
    });
    crate::tlb::load_cr3(new_l4);
    drop(old); // the old program's memory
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

// ---------------- address spaces (see mm/) ----------------

/// PTE bit marking a private page shared copy-on-write (`mm::pt::COW`).
pub const COW: F = F::BIT_9;

/// Handle a write to a copy-on-write page of the address space `l4` (DMA into a user
/// buffer). Returns false if `addr` isn't a COW page.
pub fn resolve_cow(m: &mut Memory, l4: PhysFrame, addr: u64) -> bool {
    if !(USER_START..USER_END).contains(&addr) { return false; }
    let page = addr & !0xFFF;
    if crate::mm::pt::get(m, l4, page) & crate::mm::pt::COW == 0 { return false; }
    crate::mm::fault::wp_private(m, l4, page)
}
