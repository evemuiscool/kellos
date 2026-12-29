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
//! Threads: every task (`Process`) is one thread, with its own pid (the thread id). The
//! threads of a process form a thread group named by its first thread, the leader:
//! `tgid` (what getpid returns). clone(CLONE_THREAD) adds a thread; the threads share
//! the address space (`space`, one `Mm`), the descriptor table (`fds`), root and cwd
//! (`fs`) and the signal dispositions / process-directed signals / job-control state
//! (`sig.group`), each through an `Arc`; clone without those flags copies them instead.
//! A thread that exits (exit, pthread_exit) is freed at once (`State::Dead`) unless it is
//! the leader, which stays a zombie until the last thread is gone: only then does the
//! parent get SIGCHLD and can wait4 reap it. exit_group and fatal signals end every
//! thread (`zap_group`); execve first ends the other threads and, if it is not the
//! leader, takes over the leader's pid (`de_thread`).
//!
//! Address space layout (per process):
//!   0x0000_0000..0x0001_0000      first 64 KiB: unmapped (null-pointer guard, Linux's
//!                                 vm.mmap_min_addr)
//!   0x0001_0000..0x7FFF_FFFF_F000 user space, private to the process (~128 TiB)
//!     0x40_0000                   non-PIE glibc programs are linked here (e.g. nvidia-smi)
//!     0x4040_0000                 our programs are linked here (< 2 GiB for the small code model)
//!     after the program           brk heap ([heap] VMA)
//!     0x10_0000_0000              mmap() region (gaps found first-fit above it)
//!     0x7FFF_FFFF_E000            top of the user stack (guard page above): a VMA of
//!                                 128 KiB that grows down on faults, up to 8 MiB
//!   Everything is described by VMAs (`crate::mm`) and faulted in on demand.
//!   higher half                   physical memory map, heap, kernel stacks (shared)
//!
//! Each process has its own PML4 whose lower half (slots 0..256) is its own; a slot's
//! PML3 is allocated when something is first mapped in it. The kernel lives entirely
//! in the higher half.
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
use x86_64::structures::paging::{
    PageTableFlags as F, PhysFrame,
};
use x86_64::VirtAddr;

/// The lowest user address, Linux's default vm.mmap_min_addr: pages below it stay
/// unmapped so null-pointer dereferences fault. Non-PIE programs (glibc's default link
/// address is 0x40_0000) load above it.
pub const USER_START: u64 = 0x1_0000;
/// Linux's TASK_SIZE with 4-level paging: the lower half (PML4 slots 0..256) less its
/// last page, so sysret never returns to the non-canonical address right above it.
/// CUDA reserves terabytes of address space at hints above 1 TiB.
pub const USER_END: u64 = (1 << 47) - 0x1000;
pub const STACK_TOP: u64 = USER_END - 0x1000;
pub const STACK_SIZE: u64 = 256 * 1024;
pub const MMAP_BASE: u64 = 0x10_0000_0000;
pub const KSTACK_SIZE: usize = 64 * 1024;

pub const SIGINT: u8 = 2;
pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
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

pub const DEFAULT_ENV: &[&str] = &["HOME=/root", "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/bin:/usr/bin:/disk/bin", "TERM=linux", "OS=kellos", "SHELL=/bin/sh", "USER=root"];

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
    /// `user_entry_trampoline`, which returns to user mode with `frame`.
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

/// A descriptor table, shared by the threads of a process (and clone(CLONE_FILES)).
/// Lock order: a leaf, taken under `SCHED` (`with_current`) or alone. Files are never
/// dropped under it (see the process-table rule in sync/mod.rs).
pub type FdTable = Arc<SpinLock<Vec<Option<Fd>>>>;

pub fn new_fd_table(fds: Vec<Option<Fd>>) -> FdTable { Arc::new(SpinLock::new(fds)) }

/// Root and working directory, shared by the threads of a process (clone(CLONE_FS)).
/// A leaf lock, like `FdTable`.
pub type FsRef = Arc<SpinLock<FsContext>>;

pub struct Process {
    /// The thread id.
    pub pid: Pid,
    /// The thread group (process) id: the leader's pid.
    pub tgid: Pid,
    /// The parent process (a tgid); the same for every thread of the group.
    pub ppid: Pid,
    pub pgid: Pid,
    /// Session (setsid); 0: the kernel's, whose terminal is the console.
    pub sid: Pid,
    /// Controlling terminal, if a pseudo-terminal (TIOCSCTTY); else the console.
    pub ctty: Option<Arc<crate::pty::Pty>>,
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
    /// User segment registers, FS and GS bases and TLS descriptors, as of the last switch
    /// away. The kernel never uses GS (per-CPU data is reached through
    /// IA32_KERNEL_GS_BASE only around syscall entry), so the registers hold the user's
    /// values all the time and are switched with the task. `tls` is always up to date.
    pub segs: crate::compat::seg::Segs,
    /// Where the thread's scratch area for 32-bit calls is (`compat::Scratch`; 0: none yet).
    pub compat_scratch: u64,
    fx: Box<FxArea>,
    /// Open descriptors. Replaced (the old table dropped outside SCHED) at exit.
    pub fds: FdTable,
    /// Root and working directory in the VFS. Taken out (never dropped) under SCHED:
    /// dropping the last reference to a dentry may do I/O.
    pub fs: Option<FsRef>,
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
    /// environment has KELLOS_STRACE=1 (2: every syscall), inherited by fork. 0: off.
    pub strace: u8,
    /// set_tid_address / CLONE_CHILD_CLEARTID: at exit, write 0 there and futex-wake it
    /// (pthread_join waits on it).
    pub clear_child_tid: u64,
    /// CLONE_CHILD_SETTID: write the tid there when the child first runs.
    set_child_tid: u64,
    /// set_robust_list: the head of the thread's list of held robust futexes.
    pub robust_list: u64,
    /// The signal the parent gets when this process ends (clone's low byte; SIGCHLD for
    /// fork, 0 for none).
    pub exit_signal: u8,
    /// vfork / CLONE_VFORK: the parent sleeps until this child execs or exits.
    vfork_done: Option<Arc<crate::sync::Completion>>,
    /// The C view of this task (`kc::mm::CTaskStruct`, made on first use; 0 = none).
    pub ctask: usize,
    /// Capability sets [effective, permitted, inheritable] (capget/capset), enforced by
    /// `cred::capable` and the VFS permission checks. Everyone starts with all of them;
    /// leaving uid 0 and execve change them (see `cred`).
    pub caps: [u64; 3],
    /// personality(2) value (PER_LINUX = 0): stored and inherited, not acted on.
    pub personality: u32,
    /// System call personality (Linux or Kellos, see `abi`): set by execve from the
    /// program's ELF branding, inherited by fork and clone.
    pub abi: crate::abi::Abi,
    /// Seccomp mode and filters: inherited by clone, kept by execve, never taken away.
    /// Changed under SCHED only (other threads may do it, see `seccomp`).
    pub seccomp: crate::seccomp::Seccomp,
    /// Coverage tracing into an open kcov descriptor (per thread, not inherited).
    #[cfg(kellos_kcov)]
    pub kcov: Option<Arc<crate::kcov::Trace>>,
    /// prctl(PR_SET_NO_NEW_PRIVS): inherited, never cleared.
    pub no_new_privs: bool,
    /// Signal to send this thread's process when its parent dies (PR_SET_PDEATHSIG); 0: none.
    pub pdeath_sig: u8,
    /// User and group ids (see `cred`).
    pub cred: crate::cred::Cred,
    /// The mount namespace (None: the initial one). Taken out (never dropped) under
    /// SCHED: dropping the last reference unmounts everything in it.
    pub mnt_ns: Option<Arc<vfs::mount::MntNs>>,
    /// The network namespace (dropped outside SCHED).
    pub net_ns: crate::net::ns::Ns,
    /// The PID namespace (None: the initial one), and the one new children go into, if
    /// another (unshare, setns).
    pub pid_ns: crate::pidns::Ns,
    pub child_pid_ns: Option<crate::pidns::Ns>,
    /// What semop's SEM_UNDO is to undo at exit: shared by threads (CLONE_SYSVSEM), kept
    /// by execve, not inherited by fork.
    pub sem_undo: Option<crate::ipc::sem::UndoRef>,
}

/// Every capability Linux defines (CAP_LAST_CAP = 40, CAP_CHECKPOINT_RESTORE).
pub const CAP_FULL: u64 = (1 << 41) - 1;

impl Drop for Process {
    fn drop(&mut self) { if self.ctask != 0 { crate::kc::mm::release_ctask(self.ctask); } }
}

impl Process {
    /// A task with nothing in it yet.
    fn new(pid: Pid, ppid: Pid, name: String, kind: Kind, fx: Box<FxArea>) -> Process {
        Process {
            pid, tgid: pid, ppid, pgid: pid, sid: 0, ctty: None, name, state: State::Running, kind, on_rq: false, on_cpu: false, cpu: 0, affinity: None, wchan: None,
            kernel_rsp: 0, kstack: None, space: None, segs: Default::default(), compat_scratch: 0, fx,
            fds: new_fd_table(Vec::new()), fs: None, exe_path: None,
            sig: if kind == Kind::User { crate::signal::SigState::new() } else { crate::signal::SigState::ignore_all() },
            cmdline: Vec::new(), exe: String::new(), cpu_ticks: 0,
            start_tick: crate::task::timer::ticks(), umask: 0o022, child_wq: WaitQueue::new_arc(), sleep_timer: None, kthread: None,
            strace: 0, clear_child_tid: 0, set_child_tid: 0, robust_list: 0,
            exit_signal: crate::signal::SIGCHLD, vfork_done: None, ctask: 0,
            caps: [CAP_FULL; 3], personality: 0, abi: crate::abi::Abi::Linux, seccomp: Default::default(), no_new_privs: false, pdeath_sig: 0,
            cred: crate::cred::Cred::ROOT, mnt_ns: None, net_ns: None, pid_ns: None, child_pid_ns: None, sem_undo: None,
            #[cfg(kellos_kcov)]
            kcov: None,
        }
    }
    pub fn is_user(&self) -> bool { self.kind == Kind::User }
    /// Is it the init of its PID namespace (never true in the initial one)?
    pub fn is_ns_init(&self) -> bool { self.pid_ns.as_ref().is_some_and(|n| n.is_init(self.tgid)) }
    /// Exited (a zombie, or a dead thread waiting to be freed).
    pub fn is_dead(&self) -> bool { matches!(self.state, State::Zombie(_) | State::Dead) }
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
    with_sched(|s| s.procs.get(&pid).and_then(|p| p.fds.lock().get(fd).and_then(|f| f.as_ref()).map(|f| f.file.clone())))
}

/// The same, and whether execve closes it.
pub fn fd_entry(pid: Pid, fd: usize) -> Option<(FileRef, bool)> {
    with_sched(|s| s.procs.get(&pid).and_then(|p| p.fds.lock().get(fd).and_then(|f| f.as_ref()).map(|f| (f.file.clone(), f.cloexec))))
}

/// The open descriptors of process `pid`.
pub fn fd_list(pid: Pid) -> Vec<usize> {
    with_sched(|s| s.procs.get(&pid).map(|p| p.fds.lock().iter().enumerate().filter(|(_, f)| f.is_some()).map(|(i, _)| i).collect()))
        .unwrap_or_default()
}

/// Where the program of process `pid` is (/proc/<pid>/exe).
pub fn exe_path(pid: Pid) -> Option<vfs::Path> { with_sched(|s| s.procs.get(&pid).and_then(|p| p.exe_path.clone())) }

/// The root and working directory of process `pid`.
pub fn fs_context(pid: Pid) -> Option<FsContext> { with_sched(|s| s.procs.get(&pid).and_then(|p| p.fs.as_ref().map(|f| f.lock().clone()))) }

/// What /proc shows about a process.
pub struct ProcInfo {
    pub pid: Pid, pub tgid: Pid, pub ppid: Pid, pub pgid: Pid, pub state: char, pub name: String,
    pub cmdline: Vec<u8>, pub exe: String, pub cpu_ticks: u64, pub start_tick: u64,
    /// Resident and total virtual memory.
    pub mem_kb: u64, pub vm_kb: u64,
    pub kernel_thread: bool,
    /// The CPU it runs or last ran on.
    pub cpu: usize,
    /// Live threads in its thread group (0 once they have all exited).
    pub threads: usize,
    /// uid, euid, suid, fsuid, gid, egid, sgid, fsgid.
    pub ids: [u32; 8],
    pub abi: crate::abi::Abi,
    pub no_new_privs: bool,
    /// Seccomp mode and number of filters.
    pub seccomp: (u8, usize),
}

pub fn proc_info(pid: Pid) -> Option<ProcInfo> { procs_info().into_iter().find(|p| p.pid == pid) }

/// Every task but the idle tasks (kernel threads included, like Linux's ps shows them).
pub fn procs_info() -> Vec<ProcInfo> {
    with_sched(|s| {
        s.procs.values().filter(|p| p.kind != Kind::Idle).map(|p| ProcInfo {
            pid: p.pid, tgid: p.tgid, ppid: p.ppid, pgid: p.pgid, state: state_char(p),
            name: p.name.clone(), cmdline: p.cmdline.clone(), exe: p.exe.clone(),
            cpu_ticks: p.cpu_ticks, start_tick: p.start_tick,
            mem_kb: p.space.as_ref().map(|sp| sp.rss.load(Ordering::Relaxed) * 4).unwrap_or(0),
            vm_kb: p.space.as_ref().map(|sp| sp.total_vm.load(Ordering::Relaxed) * 4).unwrap_or(0),
            kernel_thread: p.kind != Kind::User,
            cpu: p.cpu,
            threads: s.procs.values().filter(|t| t.tgid == p.tgid && !t.is_dead()).count(),
            ids: { let c = &p.cred; [c.uid, c.euid, c.suid, c.fsuid, c.gid, c.egid, c.sgid, c.fsgid] },
            abi: p.abi, no_new_privs: p.no_new_privs, seccomp: (p.seccomp.mode, p.seccomp.filters()),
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

/// `with_current`, or None before `init` (early boot: the kernel itself).
pub fn try_with_current<R>(f: impl FnOnce(&mut Process) -> R) -> Option<R> {
    let (r, wakes) = {
        let mut g = SCHED.lock();
        let s = g.as_mut()?;
        let c = current_pid();
        let r = f(s.procs.get_mut(&c).expect("current task missing"));
        (r, core::mem::take(&mut s.deferred_wakes))
    };
    for q in wakes { q.wake_all(); }
    Some(r)
}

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
            let Some(fds) = p.fds.try_lock() else { continue };
            for (i, f) in fds.iter().enumerate() {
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

    /// The live threads of thread group `tgid`, leader first (if it is alive).
    pub fn group_threads(&self, tgid: Pid) -> Vec<Pid> {
        self.procs.values().filter(|p| p.tgid == tgid && !p.is_dead()).map(|p| p.pid).collect()
    }

    /// Make thread `pid` look at its signals: wake it from an interruptible sleep (or,
    /// with `stopped`, from a job-control stop), or interrupt its user code.
    fn signal_wake(&mut self, pid: Pid, stopped: bool) {
        let Some(p) = self.procs.get_mut(&pid) else { return };
        match p.state {
            State::Interruptible => { p.state = State::Running; self.enqueue(pid); }
            State::Stopped if stopped => { p.state = State::Running; self.enqueue(pid); }
            State::Running if p.on_cpu => crate::smp::kick_signals(p.cpu),
            _ => {}
        }
    }

    /// Make every other thread of `tgid` look at its signals (a group stop started).
    pub fn kick_group(&mut self, tgid: Pid, except: Pid) {
        for t in self.group_threads(tgid) { if t != except { self.signal_wake(t, false); } }
    }

    /// Order every thread of `tgid` but `except` to exit (exit_group, fatal signals,
    /// execve). With `status`, the group is exiting: the parent will see that status.
    pub fn zap_group(&mut self, tgid: Pid, status: Option<i32>, except: Option<Pid>) {
        let threads = self.group_threads(tgid);
        if let (Some(st), Some(&t)) = (status, threads.first()) {
            let mut g = self.procs[&t].sig.group.lock();
            if g.group_exit.is_none() { g.group_exit = Some(st); }
        }
        for t in threads {
            if Some(t) == except { continue; }
            self.procs.get_mut(&t).unwrap().sig.zap = true;
            self.signal_wake(t, true);
        }
    }

    /// If process `tgid` is the init of a PID namespace, nobody can enter it any more and
    /// everyone else in it is killed.
    fn kill_pid_ns(&mut self, tgid: Pid) {
        let Some(ns) = self.procs.values().find(|p| p.tgid == tgid).and_then(|p| p.pid_ns.clone()).filter(|n| n.is_init(tgid)) else { return };
        ns.set_dead();
        let ns = Some(ns);
        let mut rest: Vec<Pid> = self.procs.values()
            .filter(|p| p.tgid != tgid && !p.is_dead() && crate::pidns::shown_in(&ns, p.pid) != 0).map(|p| p.tgid).collect();
        rest.dedup();
        for t in rest { self.zap_group(t, Some(signaled(SIGKILL)), None); }
    }

    /// Post `sig` to the process (thread group) that `pid` belongs to, unless it would be
    /// ignored, and wake a thread that can take it. Kernel threads never receive
    /// signals. Returns whether the signal was queued.
    pub fn send_signal(&mut self, pid: Pid, sig: u8) -> bool {
        let Some(tgid) = self.procs.get(&pid).filter(|p| p.kind == Kind::User).map(|p| p.tgid) else { return false };
        let threads = self.group_threads(tgid);
        let Some(&first) = threads.first() else { return false };
        let p = self.procs.get_mut(&first).unwrap();
        let was_stopped = p.sig.group.lock().stopped;
        let queued = crate::signal::post(p, sig, false);
        let continued = was_stopped && !p.sig.group.lock().stopped;
        let parent = p.ppid;
        if sig == SIGKILL {
            self.zap_group(tgid, Some(signaled(SIGKILL)), None);
        } else if queued {
            // Like Linux: the first thread that doesn't block it (the leader if it can)
            // is woken. If every thread blocks it, it waits for one to unblock it.
            let b = crate::signal::bit(sig);
            if let Some(&t) = threads.iter().find(|&&t| self.procs[&t].sig.blocked & b == 0) { self.signal_wake(t, false); }
            let q = self.procs[&first].sig.group.lock().sfd_wq.clone();
            self.defer_wake(&q); // signalfd
        }
        if continued {
            for &t in &threads {
                let p = self.procs.get_mut(&t).unwrap();
                if p.state == State::Stopped { p.state = State::Running; self.enqueue(t); }
            }
            // WCONTINUED report for the parent.
            if let Some(pp) = self.procs.get(&parent) { let q = pp.child_wq.clone(); self.defer_wake(&q); }
        }
        queued
    }

    /// Post `sig` to thread `tid` alone (tgkill, faults). A fatal SIGKILL still ends the
    /// whole process.
    pub fn send_thread_signal(&mut self, tid: Pid, sig: u8) -> bool {
        let Some(p) = self.procs.get_mut(&tid) else { return false };
        if p.kind != Kind::User || p.is_dead() { return false; }
        let tgid = p.tgid;
        let was_stopped = p.sig.group.lock().stopped;
        let queued = crate::signal::post(p, sig, true);
        let continued = was_stopped && !p.sig.group.lock().stopped;
        if sig == SIGKILL { self.zap_group(tgid, Some(signaled(SIGKILL)), None); }
        else if queued {
            self.signal_wake(tid, false);
            let q = self.procs[&tid].sig.group.lock().sfd_wq.clone();
            self.defer_wake(&q); // signalfd
        }
        if continued {
            for t in self.group_threads(tgid) {
                let p = self.procs.get_mut(&t).unwrap();
                if p.state == State::Stopped { p.state = State::Running; self.enqueue(t); }
            }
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
            p.segs = crate::compat::seg::Segs::read(p.segs.tls);
            let old_segs = p.segs;
            fxsave(&mut p.fx);
            let save: *mut u64 = &mut p.kernel_rsp;
            let kernel_l4 = s.kernel_l4;
            let n = s.procs.get_mut(&next).unwrap();
            n.on_cpu = true;
            n.cpu = percpu::cpu_id();
            fxrstor(&n.fx);
            n.segs.load(&old_segs);
            let l4 = n.space.as_ref().map(|sp| sp.l4).unwrap_or(kernel_l4);
            crate::tlb::load_cr3(l4);
            if let Some(k) = &n.kstack { set_kernel_stack(k.top()); }
            let load = n.kernel_rsp;
            cpu.prev.store(prev, Ordering::Relaxed);
            cpu.current.store(next, Ordering::Relaxed);
            cpu.abi.store(n.abi as u8, Ordering::Relaxed);
            cpu.seccomp.store(n.seccomp.mode != 0, Ordering::Relaxed);
            #[cfg(kellos_kcov)]
            crate::kcov::switch_to(n.kcov.as_deref());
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
/// was woken while switching out, tell the parent if its process is now a zombie to reap.
pub(crate) extern "C" fn finish_task_switch() {
    let prev = this_cpu().prev.load(Ordering::Relaxed);
    let mut dead = None;
    with_sched(|s| {
        let Some(p) = s.procs.get_mut(&prev) else { return };
        p.on_cpu = false;
        let user = p.kind == Kind::User;
        match p.state {
            State::Dead | State::Zombie(_) if user => {
                // Wake the parent (wait4: maybe the whole process is gone now) and the
                // group's own child_wq (an execve waiting for the other threads).
                let (parent, own, tgid) = (p.ppid, p.child_wq.clone(), p.tgid);
                if p.state == State::Dead { dead = s.procs.remove(&prev); }
                // SIGCHLD only now that wait4 can reap it (true once per process: after
                // the switch away from its last thread). Sent any earlier, a parent on
                // another CPU could get it, find nothing with WNOHANG, and wait forever.
                let told = s.procs.get(&tgid).filter(|l| reapable(s, l).is_some()).map(|l| (l.ppid, l.exit_signal));
                if let Some((pp, esig)) = told { if esig != 0 { s.send_signal(pp, esig); } }
                if let Some(pp) = s.procs.get(&parent) { let q = pp.child_wq.clone(); s.defer_wake(&q); }
                s.defer_wake(&own);
            }
            State::Dead => dead = s.procs.remove(&prev),
            State::Running if p.kind != Kind::Idle && !p.on_rq => s.enqueue(prev),
            _ => {}
        }
    });
    // Outside the lock: frees the kernel stack (and tells kthread_stop).
    match dead {
        Some(d) if d.kind == Kind::Kernel => crate::kthread::reaped(d),
        d => drop(d),
    }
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
        assert!(!p.is_dead(), "pid {} sleeps after exiting ({}:{})", c, at.file(), at.line());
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
    with_current(|p| p.sig.action_needed())
}

/// Is the current task being killed? (See `SigState::fatal_pending`.)
pub fn fatal_signal_pending() -> bool {
    // Before the scheduler exists (boot, tests) nothing can be signalled.
    if SCHED.lock().is_none() { return false; }
    let c = current_pid();
    with_sched(|s| s.procs.get(&c).is_some_and(|p| p.sig.fatal_pending()))
}

/// The kernel isn't preemptible: a loop that can run for long calls this to let other
/// tasks have the CPU when the timer or a wakeup asked for it (Linux's cond_resched).
///
/// System calls run with interrupts off, so a long one never sees its own CPU's timer
/// interrupt: the tick that would ask for the reschedule, and, on CPU 0, every kernel
/// timer (sleep wakeups), waited until the call slept or returned (seconds for a big
/// mlock populate). This is a point where sleeping is allowed, so interrupts are too:
/// let pending ones in (they run their softirqs on the way out, nothing being held).
pub fn cond_resched() {
    if crate::sync::percpu::in_atomic() { return; }
    if !interrupts::are_enabled() {
        // STI's one-instruction shadow: pending interrupts are taken after the NOP.
        unsafe { core::arch::asm!("sti", "nop", "cli", options(nostack)); }
    }
    if crate::sync::percpu::need_resched() && sched_running() { schedule(); }
}

/// Is anything waiting to run? (The idle loop.)
pub fn has_runnable() -> bool { SCHED.lock().as_ref().is_some_and(|s| s.has_runnable()) }

/// An interruptible wait for a system call. Signals with default actions (stop and
/// continue, ignored ones) are dealt with here and the wait goes on, deadline unchanged.
/// A signal with a handler, or one that kills the process, ends the wait with
/// `Err(intr)`: the caller must return, and the signal acts as the system call ends.
/// Returns Ok(true) once `cond` holds, Ok(false) at the deadline.
pub fn wait_interruptible(queues: &[&WaitQueue], deadline_ns: Option<u64>, intr: i64, mut cond: impl FnMut() -> bool) -> Result<bool, i64> {
    use crate::sync::{wait_on, WaitError, WaitOpts};
    loop {
        match wait_on(queues, WaitOpts { interruptible: true, deadline_ns }, &mut cond) {
            Ok(()) => return Ok(true),
            Err(WaitError::TimedOut) => return Ok(false),
            Err(WaitError::Interrupted) => if crate::signal::check_in_wait() { return Err(intr) },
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
        "cli", // sysretq must not be interrupted on the kernel stack it is leaving
        "mov rax, [rsp]",
        "jmp {exit}",
        finish = sym ret_from_fork,
        exit = sym syscall::return_to_user,
    );
}

/// A new user task's first kernel code (Linux's schedule_tail): finish the switch, then
/// CLONE_CHILD_SETTID's write, which needs the child's own address space.
extern "C" fn ret_from_fork() {
    finish_task_switch();
    let addr = with_current(|p| core::mem::take(&mut p.set_child_tid));
    if addr != 0 {
        interrupts::enable(); // writing may fault the page in (and sleep)
        let tid = crate::pidns::my_tid();
        let _ = syscall::write_user(addr, tid as u32);
    }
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
        // One entry per process (thread group), however many of its threads match.
        let mut targets: Vec<(Pid, bool)> = s.procs.values()
            .filter(|p| p.pid != 0 && p.kind != Kind::Idle && !p.is_dead() && pred(p))
            .map(|p| (p.tgid, p.is_user())).collect();
        targets.sort_unstable();
        targets.dedup();
        let mut delivered = 0;
        for &(pid, user) in &targets {
            if user && s.send_signal(pid, sig) { delivered += 1; }
        }
        (targets.len(), delivered)
    })
}

/// Live user processes (thread groups), zombies not counted: shutdown waits for 0.
pub fn user_process_count() -> usize {
    with_sched(|s| {
        let mut g: Vec<Pid> = s.procs.values().filter(|p| p.is_user() && !p.is_dead()).map(|p| p.tgid).collect();
        g.sort_unstable();
        g.dedup();
        g.len()
    })
}

pub fn kill(pid: Pid, sig: u8) -> bool { signal_where(sig, |p| p.pid == pid).0 > 0 }

/// Send `sig` to thread `tid` alone (SIGPIPE, like Linux's send_sig to the writer).
pub fn kill_thread(tid: Pid, sig: u8) -> bool { with_sched(|s| s.send_thread_signal(tid, sig)) }

/// Carry out default actions of pending signals (terminating the process if needed).
/// Returns true if a signal with a user handler is pending: blocking system calls must
/// then return EINTR so it can run.
pub fn check_signals() -> bool {
    crate::signal::check()
}

/// exit_group(): end every thread of the current process (the others are told to exit
/// and do so on their own) and then this one. The parent sees `wstatus`.
pub fn exit_current(wstatus: i32) -> ! {
    with_sched(|s| {
        let me = current_pid();
        let tgid = s.procs[&me].tgid;
        s.zap_group(tgid, Some(wstatus), Some(me));
    });
    exit_thread(wstatus)
}

/// exit(): end the current thread. The process ends with its last thread: the leader
/// stays as a zombie until then, other threads are freed at once.
pub fn exit_thread(wstatus: i32) -> ! {
    #[cfg(kellos_kcov)]
    crate::kcov::stop_current();
    let (tid, clear_tid, robust, vfork) =
        with_current(|p| (crate::pidns::shown_in(&p.pid_ns, p.pid), core::mem::take(&mut p.clear_child_tid), core::mem::take(&mut p.robust_list), p.vfork_done.take()));
    if let Some(v) = vfork { v.complete(); }
    // While the address space is still ours: release robust futexes and tell joiners.
    if robust != 0 { crate::futex::exit_robust_list(robust, tid as u32); }
    if clear_tid != 0 && syscall::write_user(clear_tid, 0u32).is_ok() { crate::futex::wake_any(clear_tid, 1); }
    crate::compat::release_scratch();
    // The address space next, while this is still an ordinary task: unmapping may
    // sleep (dirty shared pages, closing mapped files). Other threads may keep it alive.
    if let Some(mm) = with_current(|p| p.space.take()) {
        let k = memory::with(|m| m.kernel_l4);
        crate::tlb::load_cr3(k);
        drop(mm);
    }
    crate::ipc::sem::exit();
    // Then files, cwd and exe, also while still Running: the last close can sleep for a
    // long time (closing /dev/nvidia0 shuts the GPU down), and a sleep once the state
    // below says Zombie/Dead would overwrite it and bring the task back to life.
    // (Linux's do_exit: exit_files before exit_notify.)
    drop(with_current(|p| (core::mem::replace(&mut p.fds, new_fd_table(Vec::new())), p.fs.take(), p.exe_path.take(), p.mnt_ns.take(), p.net_ns.take())));
    end_pid_ns();
    interrupts::disable();
    let (status, tgid, space) = with_sched(|s| {
        let cur = current_pid();
        assert!(cur != 0, "pid 0 tried to exit");
        let (tgid, leader) = { let p = &s.procs[&cur]; (p.tgid, p.pid == p.tgid) };
        let last = !s.procs.values().any(|t| t.tgid == tgid && t.pid != cur && !t.is_dead());
        if last {
            // The process is gone: re-parent its children (finish_task_switch tells its
            // parent).
            // Its PID namespace's init takes them; an init takes the whole namespace along
            // (`end_pid_ns` has, unless a thread of ours was still about then).
            let ns = s.procs[&cur].pid_ns.clone();
            s.kill_pid_ns(tgid);
            let init = ns.map_or(INIT_PID.load(Ordering::Relaxed), |n| n.init());
            let new_parent = if init != tgid && s.procs.contains_key(&init) { init } else { 0 };
            let orphans: Vec<(Pid, bool, u8)> = s.procs.values().filter(|p| p.ppid == tgid && p.tgid != tgid)
                .map(|p| (p.pid, p.pid == p.tgid && p.sig.group.lock().stopped, p.pdeath_sig)).collect();
            for &(o, stopped, pdeath) in &orphans {
                s.procs.get_mut(&o).unwrap().ppid = new_parent;
                if pdeath != 0 { s.send_signal(o, pdeath); }
                // Orphaned stopped job: nobody is left to `fg` it (Linux: SIGHUP + SIGCONT).
                if stopped {
                    s.send_signal(o, crate::signal::SIGHUP);
                    s.send_signal(o, crate::signal::SIGCONT);
                }
            }
            if !orphans.is_empty() {
                if let Some(np) = s.procs.get(&new_parent) { let q = np.child_wq.clone(); s.defer_wake(&q); }
            }
            let p = &s.procs[&cur];
            let mut g = p.sig.group.lock();
            g.alarm = None;
            g.timers.clear();
        }
        let p = s.procs.get_mut(&cur).unwrap();
        p.state = if leader { State::Zombie(wstatus) } else { State::Dead };
        let status = if last { Some(p.sig.group.lock().group_exit.unwrap_or(wstatus)) } else { None };
        (status, tgid, p.space.take())
    });
    // (The address space went above; `space` is None unless something raced. Nothing
    // here may sleep any more: see the file close above.)
    drop(space);
    // Once per process, when its last thread goes (threads come and go quietly).
    if let Some(st) = status { serial_println!("[proc] pid {} exited, wstatus {:#x}", tgid, st); }
    schedule(); // the parent is told in finish_task_switch, once we're off the CPU
    unreachable!("an exited task was scheduled");
}

/// The current thread is exiting: if it is the last of a PID namespace's init, everything
/// else in the namespace goes first, so that whoever waits for init knows it is gone.
fn end_pid_ns() {
    let (ns, tgid, wq) = with_current(|p| (p.pid_ns.clone().filter(|n| n.is_init(p.tgid)), p.tgid, p.child_wq.clone()));
    if ns.is_none() || with_sched(|s| s.group_threads(tgid).len()) > 1 { return; }
    with_sched(|s| s.kill_pid_ns(tgid));
    // Orphans become our children: reap them until nobody is left. Those with a parent
    // outside (setns) are for it to reap.
    let gone = || with_sched(|s| {
        let dead: Vec<Pid> = s.procs.values().filter(|p| p.ppid == tgid && reapable(s, p).is_some()).map(|p| p.pid).collect();
        for pid in dead { s.procs.remove(&pid); }
        !s.procs.values().any(|p| p.tgid != tgid && (!p.is_dead() || p.ppid == tgid) && crate::pidns::shown_in(&ns, p.pid) != 0)
    });
    // Not every one of them wakes us when it goes: look now and then.
    while !wq.wait_event_timeout(gone, 10_000_000) {}
}

/// Can zombie `p` be reaped: off its CPU, and every other thread of its group freed?
/// Returns its wait status (a group exit's, if there was one).
fn reapable(s: &Scheduler, p: &Process) -> Option<i32> {
    let State::Zombie(st) = p.state else { return None };
    if p.on_cpu || p.pid != p.tgid || s.procs.values().any(|t| t.tgid == p.pid && t.pid != p.pid) { return None; }
    Some(p.sig.group.lock().group_exit.unwrap_or(st))
}

/// Remove a zombie and return its wait status.
pub fn try_reap(pid: Pid) -> Option<i32> {
    with_sched(|s| {
        let st = reapable(s, s.procs.get(&pid)?)?;
        s.procs.remove(&pid);
        Some(st)
    })
}

/// Reap zombies whose parent is the kernel (orphans, and processes the kernel spawned
/// that nobody waits for).
pub fn reap_orphans(except: Pid) {
    with_sched(|s| {
        let dead: Vec<Pid> = s.procs.values()
            .filter(|p| p.ppid == 0 && p.pid != 0 && p.pid != except && reapable(s, p).is_some())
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
    let me = with_current(|p| p.tgid);
    let ready = || with_sched(|s| s.procs.values().any(|c| c.ppid == me && c.pid != me && reapable(s, c).is_some()));
    wq.wait_event_timeout(ready, ms * 1_000_000);
}

// Options of wait4 and waitid.
pub const WNOHANG: u64 = 1;
/// waitid calls it WSTOPPED.
pub const WUNTRACED: u64 = 2;
pub const WEXITED: u64 = 4;
pub const WCONTINUED: u64 = 8;
/// Leave the child as it is, for a later wait to report again.
pub const WNOWAIT: u64 = 0x0100_0000;

/// The children a wait is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitFor { Any, Pid(Pid), Group(Pid) }

/// What a wait found: the child (and what the caller knows it as), `status` as wait4 encodes it, the child's CPU ticks and real uid.
#[derive(Clone, Copy, Debug)]
pub struct Waited { pub pid: Pid, pub shown: Pid, pub status: i32, pub ticks: u64, pub uid: u32 }

/// Wait for a child to exit (WEXITED; it is reaped), stop (WUNTRACED, status 0x7f |
/// sig << 8) or continue (WCONTINUED, 0xffff), each reported once unless WNOWAIT.
/// `None`: WNOHANG, and nothing to report.
pub fn wait_child(target: WaitFor, options: u64) -> Result<Option<Waited>, i64> {
    let keep = options & WNOWAIT != 0;
    let scan = || with_sched(|s| {
        // Children of any thread of ours (they all have our tgid as parent); only
        // their leaders stand for them.
        let (me, ns) = { let p = &s.procs[&current_pid()]; (p.tgid, p.pid_ns.clone()) };
        let mut any = false;
        let mut zombie = None;
        for p in s.procs.values() {
            let matches = p.pid != 0 && p.ppid == me && p.kind == Kind::User && p.pid == p.tgid
                && match target { WaitFor::Any => true, WaitFor::Pid(t) => p.pid == t, WaitFor::Group(g) => p.pgid == g };
            if !matches { continue; }
            let found = |status, ticks| Waited { pid: p.pid, shown: crate::pidns::shown_in(&ns, p.pid), status, ticks, uid: p.cred.uid };
            if let State::Zombie(_) = p.state {
                // Nothing more will come of it for a wait that isn't for exits.
                if options & WEXITED == 0 && reapable(s, p).is_some() { continue; }
                any = true;
                // Reapable once off its CPU and its other threads are gone:
                // finish_task_switch wakes us when that changes.
                if let Some(st) = reapable(s, p) {
                    let ticks = s.procs.values().filter(|t| t.tgid == p.pid).map(|t| t.cpu_ticks).sum();
                    zombie = Some(found(st, ticks));
                    break;
                }
                continue;
            }
            any = true;
            let mut g = p.sig.group.lock();
            if options & WUNTRACED != 0 {
                if let Some(sig) = g.stop_report {
                    if !keep { g.stop_report = None; }
                    return Ok(Some(found(0x7f | (sig as i32) << 8, 0)));
                }
            }
            if options & WCONTINUED != 0 && g.cont_report {
                g.cont_report = keep;
                return Ok(Some(found(0xffff, 0)));
            }
        }
        match zombie {
            Some(w) => { if !keep { s.procs.remove(&w.pid); } Ok(Some(w)) }
            None if !any => Err(ECHILD),
            None => Ok(None),
        }
    });
    if options & WNOHANG != 0 { return scan(); }
    let wq = with_current(|p| p.child_wq.clone());
    let mut result = Ok(None);
    let r = wq.wait_event_interruptible(|| { result = scan(); !matches!(result, Ok(None)) });
    match (r, result) {
        (_, Ok(Some(v))) => Ok(Some(v)),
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
    let loaded = crate::mm::exec::load(&exe, path, &argv, &envp, &Default::default()).map_err(|e| {
        serial_println!("[proc] spawn {}: {}", path, e);
        e.errno
    })?;
    drop(exe);
    let frame = loaded.frame();
    let segs = crate::compat::seg::Segs::new_program(loaded.is32());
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
        p.abi = loaded.abi;
        p.segs = segs;
        p.fds = new_fd_table(vec![stdio.clone(), stdio.clone(), stdio]);
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        p.exe_path = Some(exe_path);
        p.fs = Some(Arc::new(SpinLock::new(fsc)));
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

/// clone(2) flags.
pub mod clone_flags {
    pub const CSIGNAL: u64 = 0xff;
    pub const CLONE_VM: u64 = 0x100;
    pub const CLONE_FS: u64 = 0x200;
    pub const CLONE_FILES: u64 = 0x400;
    pub const CLONE_SIGHAND: u64 = 0x800;
    pub const CLONE_PIDFD: u64 = 0x1000;
    pub const CLONE_PTRACE: u64 = 0x2000;
    pub const CLONE_VFORK: u64 = 0x4000;
    pub const CLONE_PARENT: u64 = 0x8000;
    pub const CLONE_THREAD: u64 = 0x10000;
    pub const CLONE_NEWNS: u64 = 0x20000;
    pub const CLONE_SYSVSEM: u64 = 0x40000;
    pub const CLONE_SETTLS: u64 = 0x80000;
    pub const CLONE_PARENT_SETTID: u64 = 0x100000;
    pub const CLONE_CHILD_CLEARTID: u64 = 0x200000;
    pub const CLONE_DETACHED: u64 = 0x400000;
    pub const CLONE_UNTRACED: u64 = 0x800000;
    pub const CLONE_CHILD_SETTID: u64 = 0x1000000;
    pub const CLONE_IO: u64 = 0x8000_0000;
    pub const CLONE_NEWUSER: u64 = 0x1000_0000;
    pub const CLONE_NEWPID: u64 = 0x2000_0000;
    pub const CLONE_NEWNET: u64 = 0x4000_0000;
    /// The other namespaces, and cgroups: not supported.
    pub const UNSUPPORTED: u64 = 0x0e00_0000 | CLONE_PIDFD;
}

/// What clone / clone3 asked for.
#[derive(Default, Clone, Copy, Debug)]
pub struct CloneArgs {
    pub flags: u64,
    /// Sent to the parent when the child process ends (0: none).
    pub exit_signal: u8,
    /// The child's user stack pointer (0: the parent's).
    pub stack: u64,
    pub parent_tid: u64,
    pub child_tid: u64,
    pub tls: u64,
    /// CLONE_SETTLS of a 32-bit program: (TLS entry, descriptor, %gs) instead of `tls`.
    /// %gs 0: the same as the parent's.
    pub tls_desc: Option<(usize, u64, u16)>,
}

/// fork(): duplicate the current process. The child returns 0 from the syscall.
pub fn fork(frame: &SyscallFrame) -> Result<Pid, i64> {
    clone(frame, &CloneArgs { exit_signal: crate::signal::SIGCHLD, ..Default::default() })
}

/// clone(): a new thread of this process (CLONE_THREAD) or a new process, sharing what
/// the flags say (address space, descriptor table, root/cwd) and copying the rest. The
/// child starts where the parent is, returning 0 from the syscall, on `args.stack` if
/// given. Returns the child's pid (thread id) as the parent sees it.
pub fn clone(frame: &SyscallFrame, a: &CloneArgs) -> Result<Pid, i64> {
    use clone_flags::*;
    let f = a.flags;
    if f & UNSUPPORTED != 0 {
        serial_println!("[proc] clone flags {:#x} unsupported", f & UNSUPPORTED);
        return Err(EINVAL);
    }
    // Like Linux: threads share signal handlers, which need a shared address space.
    if f & CLONE_THREAD != 0 && f & CLONE_SIGHAND == 0 { return Err(EINVAL); }
    if f & CLONE_SIGHAND != 0 && f & CLONE_VM == 0 { return Err(EINVAL); }
    // Threads share their user namespace, and what CLONE_FS shares is in one namespace.
    if f & CLONE_NEWUSER != 0 && f & (CLONE_THREAD | CLONE_FS) != 0 || f & CLONE_NEWNS != 0 && f & CLONE_FS != 0 { return Err(EINVAL); }
    if f & CLONE_SETTLS != 0 && a.tls >= USER_END { return Err(EPERM); } // must be a user address
    let thread = f & CLONE_THREAD != 0;
    let (sid, ctty) = with_current(|p| (p.sid, p.ctty.clone()));
    let (tgid, my_ppid, parent_mm, fds, fsc, pgid, sig, name, cmdline, exe, exe_path, umask, strace, child_wq, my_esig) = with_current(|p| {
        let sp = p.space.clone().expect("clone from kernel thread");
        let fds = if f & CLONE_FILES != 0 { p.fds.clone() } else { new_fd_table(p.fds.lock().clone()) };
        let fsc = if f & CLONE_FS != 0 { p.fs.clone() } else { p.fs.as_ref().map(|c| Arc::new(SpinLock::new(c.lock().clone()))) };
        let sig = if thread { p.sig.new_thread() } else { p.sig.fork() };
        (p.tgid, p.ppid, sp, fds, fsc, p.pgid, sig, p.name.clone(), p.cmdline.clone(), p.exe.clone(), p.exe_path.clone(),
         p.umask, p.strace, p.child_wq.clone(), p.exit_signal)
    });
    let (mut caps, personality, abi, mut cred, mut mnt_ns) = with_current(|p| (p.caps, p.personality, p.abi, p.cred.clone(), p.mnt_ns.clone()));
    let (my_pid_ns, child_pid_ns, mut net_ns) = with_current(|p| (p.pid_ns.clone(), p.child_pid_ns.clone(), p.net_ns.clone()));
    // Threads share their PID namespace, so none can start once new children go elsewhere.
    if thread && (f & CLONE_NEWPID != 0 || child_pid_ns.is_some()) { return Err(EINVAL); }
    // Neither can an init's child be its sibling: nobody in the namespace could reap it.
    if f & CLONE_PARENT != 0 && with_current(|p| p.is_ns_init()) { return Err(EINVAL); }
    if f & CLONE_NEWUSER != 0 { (cred, caps) = new_user_ns()?; }
    let mut pid_ns = child_pid_ns.unwrap_or_else(|| my_pid_ns.clone());
    if f & CLONE_NEWPID != 0 { pid_ns = Some(new_pid_ns(&pid_ns, &cred, caps[0])?); }
    if pid_ns.as_ref().is_some_and(|n| n.is_dead()) { return Err(ENOMEM); }
    if f & CLONE_NEWNET != 0 { net_ns = Some(new_net_ns(&cred, caps[0])?); }
    if f & CLONE_NEWNS != 0 { mnt_ns = Some(new_mnt_ns(&cred, caps[0], fsc.as_ref().expect("clone without a cwd"))?); }
    // On failure the clones above are dropped here, outside the scheduler lock.
    let child_mm = if f & CLONE_VM != 0 { parent_mm.clone() } else { crate::mm::fork_mm(&parent_mm)? };
    drop(parent_mm);
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    crate::pidns::enter(&pid_ns, pid);
    let shown = crate::pidns::shown_in(&my_pid_ns, pid);
    if f & CLONE_PARENT_SETTID != 0 { syscall::write_user(a.parent_tid, shown as u32)?; }
    let mut fx = Box::new(FxArea([0; 512]));
    fxsave(&mut fx);
    let mut child_frame = *frame;
    child_frame.rax = 0;
    if a.stack != 0 { child_frame.user_rsp = a.stack; }
    let mut kstack = KStack::new();
    let kernel_rsp = kstack.prepare(&child_frame);
    let mut p = Process::new(pid, if thread || f & CLONE_PARENT != 0 { my_ppid } else { tgid }, name, Kind::User, fx);
    if thread {
        p.tgid = tgid;
        p.exit_signal = 0;
        p.child_wq = child_wq; // wait4 from any thread sees the same children
    } else {
        // CLONE_PARENT: the parent is told with the signal it gets for us.
        p.exit_signal = if f & CLONE_PARENT != 0 { my_esig } else { a.exit_signal };
    }
    p.pgid = pgid;
    p.sid = sid;
    p.ctty = ctty;
    p.kernel_rsp = kernel_rsp;
    p.kstack = Some(kstack);
    p.space = Some(child_mm);
    p.segs = crate::compat::seg::current();
    if f & CLONE_SETTLS != 0 {
        match a.tls_desc {
            None => { p.segs.fs = 0; p.segs.fs_base = a.tls; }
            Some((slot, desc, gs)) => { p.segs.tls[slot] = desc; if gs != 0 { p.segs.gs = gs; } }
        }
    }
    // The scratch area came with the copied address space; a shared one has only ours.
    if f & CLONE_VM == 0 { p.compat_scratch = with_current(|p| p.compat_scratch); }
    p.fds = fds; p.fs = fsc; p.sig = sig; p.cmdline = cmdline; p.exe = exe; p.exe_path = exe_path; p.umask = umask;
    // Two tasks in one address space can't share an alternate signal stack (a vfork
    // parent waits meanwhile).
    if f & (CLONE_VM | CLONE_VFORK) == CLONE_VM { p.sig.alt = crate::signal::AltStack::NONE; }
    p.strace = strace;
    p.caps = caps; p.personality = personality; p.abi = abi; p.cred = cred; p.mnt_ns = mnt_ns; p.net_ns = net_ns; p.pid_ns = pid_ns.clone();
    if f & CLONE_SYSVSEM != 0 { p.sem_undo = Some(crate::ipc::sem::current_undo()); }
    if f & CLONE_CHILD_CLEARTID != 0 { p.clear_child_tid = a.child_tid; }
    if f & CLONE_CHILD_SETTID != 0 { p.set_child_tid = a.child_tid; }
    let vfork = (f & CLONE_VFORK != 0).then(|| Arc::new(crate::sync::Completion::new()));
    p.vfork_done = vfork.clone();
    with_sched(|s| {
        // Read here, not with the rest above: another thread's seccomp TSYNC since then
        // changed ours, and it can't see the new thread before this.
        let me = &s.procs[&current_pid()];
        p.seccomp = me.seccomp.clone();
        p.no_new_privs = me.no_new_privs;
        s.procs.insert(pid, Box::new(p));
        s.enqueue(pid);
        // Its namespace's init may have ended since we looked.
        if pid_ns.as_ref().is_some_and(|n| n.is_dead()) { s.zap_group(pid, Some(signaled(SIGKILL)), None); }
        crate::pidns::prune(&pid_ns, || s.procs.values().flat_map(|p| [p.pid, p.tgid, p.pgid, p.sid]).collect());
    });
    // vfork: the child borrows our memory until it execs or exits.
    if let Some(v) = vfork { v.wait(); }
    Ok(shown)
}

// ---------------- namespaces ----------------

/// The credentials and capabilities of the current process in a new user namespace of
/// its own: every capability there, none outside.
fn new_user_ns() -> Result<(crate::cred::Cred, [u64; 3]), i64> {
    let cred = crate::cred::current();
    // From a chroot, a namespace's CAP_SYS_CHROOT would be a way out.
    let ns_root = with_current(|p| p.mnt_ns.clone()).map_or_else(vfs::mount::root_path, |n| n.root_path());
    if !vfs::current_root().same(&ns_root) { return Err(EPERM); }
    let ns = crate::userns::create(&cred)?;
    Ok((crate::cred::Cred { ns: Some(ns), keepcaps: false, ..cred }, [CAP_FULL, CAP_FULL, 0]))
}

/// A new PID namespace in `parent` for (the children of) a process with credentials
/// `cred` and effective capabilities `caps`.
fn new_pid_ns(parent: &crate::pidns::Ns, cred: &crate::cred::Cred, caps: u64) -> Result<Arc<crate::pidns::PidNs>, i64> {
    if caps & 1 << crate::cred::CAP_SYS_ADMIN == 0 { return Err(EPERM); }
    crate::pidns::create(parent, cred.ns.clone())
}

/// The same for a new network namespace.
fn new_net_ns(cred: &crate::cred::Cred, caps: u64) -> Result<Arc<crate::net::ns::NetNs>, i64> {
    if caps & 1 << crate::cred::CAP_SYS_ADMIN == 0 { return Err(EPERM); }
    Ok(crate::net::ns::create(cred.ns.clone()))
}

/// A copy of the current mount namespace for a process with credentials `cred` and
/// effective capabilities `caps`, moving `fs` (not in use yet, or only by the current
/// thread) into it.
fn new_mnt_ns(cred: &crate::cred::Cred, caps: u64, fs: &FsRef) -> Result<Arc<vfs::mount::MntNs>, i64> {
    if caps & 1 << crate::cred::CAP_SYS_ADMIN == 0 { return Err(EPERM); }
    let mut c = fs.lock().clone();
    let ns = vfs::mount::copy_ns(&mut c, cred.ns.clone());
    let old = core::mem::replace(&mut *fs.lock(), c);
    drop(old);
    Ok(ns)
}

/// Give the current thread a descriptor table of its own.
pub fn unshare_files() {
    let old = with_current(|p| (Arc::strong_count(&p.fds) > 1).then(|| {
        let copy = new_fd_table(p.fds.lock().clone());
        core::mem::replace(&mut p.fds, copy)
    }));
    drop(old);
}

/// unshare(2): stop sharing what `flags` says with other threads and processes, or move
/// to new namespaces.
pub fn unshare(flags: u64) -> syscall::SysResult {
    use clone_flags::*;
    // Only possible (and then nothing to do) in a process with one thread.
    const ALONE: u64 = CLONE_THREAD | CLONE_SIGHAND | CLONE_VM | CLONE_NEWUSER;
    if flags & !(ALONE | CLONE_FS | CLONE_FILES | CLONE_SYSVSEM | CLONE_NEWNS | CLONE_NEWPID | CLONE_NEWNET) != 0 { return Err(EINVAL); }
    if flags & ALONE != 0 {
        let tgid = with_current(|p| p.tgid);
        if with_sched(|s| s.group_threads(tgid).len()) > 1 { return Err(EINVAL); }
    }
    let new = if flags & CLONE_NEWUSER != 0 { Some(new_user_ns()?) } else { None };
    // A process keeps its pid for life: only its children go into the new namespace.
    let pid_ns = if flags & CLONE_NEWPID != 0 {
        let (own, child, cred, caps) = with_current(|p| (p.pid_ns.clone(), p.child_pid_ns.clone(), p.cred.clone(), p.caps[0]));
        if child.is_some() { return Err(EINVAL); }
        let (cred, caps) = match &new { Some((c, caps)) => (c.clone(), caps[0]), None => (cred, caps) };
        Some(Some(new_pid_ns(&own, &cred, caps)?))
    } else { None };
    let net = if flags & CLONE_NEWNET != 0 {
        let (cred, caps) = match &new { Some((c, caps)) => (c.clone(), caps[0]), None => with_current(|p| (p.cred.clone(), p.caps[0])) };
        Some(new_net_ns(&cred, caps)?)
    } else { None };
    // A new context first: the namespace moves it, not the one we share.
    let fs = with_current(|p| p.fs.as_ref().map(|c| Arc::new(SpinLock::new(c.lock().clone())))).ok_or(EINVAL)?;
    let mnt = if flags & CLONE_NEWNS != 0 {
        let (cred, caps) = match &new { Some((c, caps)) => (c.clone(), caps[0]), None => with_current(|p| (p.cred.clone(), p.caps[0])) };
        Some(new_mnt_ns(&cred, caps, &fs)?)
    } else { None };
    if flags & CLONE_FILES != 0 { unshare_files(); }
    if flags & CLONE_SYSVSEM != 0 { crate::ipc::sem::exit(); }
    let old = with_current(|p| {
        if let Some((cred, caps)) = new { p.cred = cred; p.caps = caps; p.pdeath_sig = 0; }
        if pid_ns.is_some() { p.child_pid_ns = pid_ns; }
        let old_ns = (mnt.and_then(|m| p.mnt_ns.replace(m)), net.and_then(|n| p.net_ns.replace(n)));
        let old_fs = if flags & (CLONE_FS | CLONE_NEWNS | CLONE_NEWUSER) != 0 { p.fs.replace(fs) } else { Some(fs) };
        (old_ns, old_fs)
    });
    drop(old); // outside the scheduler lock
    Ok(0)
}

/// setns(2): move to the namespace of an open /proc/<pid>/ns file.
pub fn setns(fd: u64, kind: u64) -> syscall::SysResult {
    use vfs::procfs::{ns_of_file, NsRef};
    use clone_flags::*;
    let f = vfs::syscalls::get_file(fd)?;
    let ns = ns_of_file(&f).ok_or(EINVAL)?;
    let is = match &ns { NsRef::User(_) => CLONE_NEWUSER, NsRef::Mnt(_) => CLONE_NEWNS, NsRef::Pid(_) => CLONE_NEWPID, NsRef::Net(_) => CLONE_NEWNET, NsRef::Other => return Err(EINVAL) };
    if kind != 0 && kind != is { return Err(EINVAL); }
    let (tgid, shared) = with_current(|p| (p.tgid, p.fs.as_ref().is_some_and(|c| Arc::strong_count(c) > 1)));
    let admin = crate::cred::CAP_SYS_ADMIN;
    let old = match ns {
        NsRef::User(ns) => {
            if crate::userns::same(&ns, &crate::userns::current()) || shared || with_sched(|s| s.group_threads(tgid).len()) > 1 { return Err(EINVAL); }
            if !crate::userns::current_capable(&ns, admin) { return Err(EPERM); }
            with_current(|p| { p.cred.ns = ns; p.caps = [CAP_FULL, CAP_FULL, 0]; p.cred.keepcaps = false; p.pdeath_sig = 0; });
            return Ok(0);
        }
        // For children from now on, and only downwards.
        NsRef::Pid(ns) => {
            let (own, caps) = with_current(|p| (p.pid_ns.clone(), p.caps[0]));
            let owner = ns.as_ref().and_then(|n| n.owner.clone());
            if caps & 1 << admin == 0 || !crate::userns::current_capable(&owner, admin) { return Err(EPERM); }
            if !crate::pidns::is_within(&ns, &own) { return Err(EINVAL); }
            with_current(|p| p.child_pid_ns = (!crate::pidns::same(&ns, &own)).then_some(ns));
            return Ok(0);
        }
        NsRef::Net(ns) => {
            let own = with_current(|p| p.caps[0] & (1 << admin) != 0);
            if !own || !crate::net::ns::capable(&ns, admin) { return Err(EPERM); }
            let old = with_current(|p| core::mem::replace(&mut p.net_ns, ns));
            drop(old); // outside the scheduler lock
            return Ok(0);
        }
        NsRef::Mnt(ns) => {
            let owner = ns.as_ref().and_then(|n| n.owner.clone());
            let own = with_current(|p| p.caps[0] & (1 << admin) != 0 && p.caps[0] & (1 << crate::cred::CAP_SYS_CHROOT) != 0);
            if !own || !crate::userns::current_capable(&owner, admin) { return Err(EPERM); }
            if shared { return Err(EINVAL); }
            let root = ns.as_ref().map_or_else(vfs::mount::root_path, |n| n.root_path());
            let c = Arc::new(SpinLock::new(FsContext { root: root.clone(), cwd: root }));
            with_current(|p| (core::mem::replace(&mut p.mnt_ns, ns), p.fs.replace(c)))
        }
        NsRef::Other => return Err(EINVAL),
    };
    drop(old);
    Ok(0)
}

/// pivot_root: every process whose root or working directory is `old` gets `new`.
pub fn replace_root(old: &vfs::Path, new: &vfs::Path) {
    let dropped: Vec<vfs::Path> = with_sched(|s| {
        let mut v = Vec::new();
        for p in s.procs.values() {
            let Some(fs) = &p.fs else { continue };
            let mut c = fs.lock();
            if c.root.same(old) { v.push(core::mem::replace(&mut c.root, new.clone())); }
            if c.cwd.same(old) { v.push(core::mem::replace(&mut c.cwd, new.clone())); }
        }
        v
    });
    drop(dropped); // outside the scheduler lock
}

/// The user namespace of process `pid`.
pub fn user_ns(pid: Pid) -> Option<crate::userns::Ns> { with_sched(|s| s.procs.get(&pid).map(|p| p.cred.ns.clone())) }

/// The PID namespace of process `pid`, and that of its new children.
pub fn pid_ns(pid: Pid) -> Option<(crate::pidns::Ns, crate::pidns::Ns)> {
    with_sched(|s| s.procs.get(&pid).map(|p| (p.pid_ns.clone(), p.child_pid_ns.clone().unwrap_or_else(|| p.pid_ns.clone()))))
}

/// The network namespace of process `pid` (None: no such process, or it has ended).
pub fn net_ns(pid: Pid) -> Option<crate::net::ns::Ns> {
    with_sched(|s| s.procs.get(&pid).filter(|p| !p.is_dead()).map(|p| p.net_ns.clone()))
}

/// The mount namespace of process `pid`.
pub fn mnt_ns(pid: Pid) -> Option<Option<Arc<vfs::mount::MntNs>>> { with_sched(|s| s.procs.get(&pid).map(|p| p.mnt_ns.clone())) }

/// set_tid_address(): where to clear (and futex-wake) the thread id at exit.
pub fn set_tid_address(addr: u64) -> Pid {
    with_current(|p| { p.clear_child_tid = addr; crate::pidns::shown_in(&p.pid_ns, p.pid) })
}

/// execve from a multi-threaded process (Linux's de_thread): every other thread is told
/// to exit and waited for. If the caller isn't the leader it then takes over the
/// leader's pid, so the process keeps its pid. Returns false if this thread was itself
/// told to exit, before (another thread's execve came first: waiting for that one, which
/// waits for us, would never end) or meanwhile.
fn de_thread() -> bool {
    let (me, tgid) = with_current(|p| (p.pid, p.tgid));
    let alone = with_sched(|s| {
        if s.procs[&me].sig.zap { return None; }
        let alone = me == tgid && s.procs.values().all(|t| t.tgid != tgid || t.pid == me);
        if !alone { s.zap_group(tgid, None, Some(me)); }
        Some(alone)
    });
    match alone { None => return false, Some(true) => return true, Some(false) => {} }
    // finish_task_switch wakes the group's child_wq as each thread goes.
    let wq = with_current(|p| p.child_wq.clone());
    wq.wait_event(|| with_sched(|s| s.procs.values().all(|t| {
        t.tgid != tgid || t.pid == me || (t.pid == tgid && matches!(t.state, State::Zombie(_)) && !t.on_cpu)
    })));
    if with_current(|p| p.sig.zap) { return false; }
    if me != tgid {
        let (leader, timer) = with_sched(|s| {
            let leader = s.procs.remove(&tgid).expect("thread group without leader");
            let mut p = s.procs.remove(&me).unwrap();
            p.pid = tgid;
            p.ppid = leader.ppid;
            p.exit_signal = leader.exit_signal;
            p.start_tick = leader.start_tick;
            p.cpu_ticks += leader.cpu_ticks;
            let timer = p.sleep_timer.take(); // its callback wakes the old pid
            s.procs.insert(tgid, p);
            this_cpu().current.store(tgid, Ordering::Relaxed);
            (leader, timer)
        });
        drop(leader);
        drop(timer);
        serial_println!("[proc] thread {} took over pid {} in execve", me, tgid);
    }
    true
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
    // The new credentials (set-user-ID and set-group-ID bits, capabilities), installed
    // at the point of no return.
    let (mode, fuid, fgid) = { let m = exe.inode.meta.lock(); (m.mode, m.uid, m.gid) };
    let nosuid = exe_path.mnt.flags.load(Ordering::Relaxed) & vfs::mount::MS_NOSUID != 0;
    let (new_cred, new_caps, secure) = crate::cred::exec_creds(mode, fuid, fgid, nosuid);
    let (u, g) = (crate::userns::shown_uid, crate::userns::shown_gid);
    let ids = crate::mm::exec::AuxIds { uid: u(new_cred.uid), euid: u(new_cred.euid), gid: g(new_cred.gid), egid: g(new_cred.egid), secure };
    let loaded = crate::mm::exec::load(&exe, path, &argv, &envp, &ids).map_err(|e| {
        serial_println!("[proc] execve {}: {}", path, e);
        e.errno
    })?;
    drop(exe);
    // Point of no return: the other threads go, then the old program.
    if !de_thread() { drop(loaded); exit_thread(0); }
    // Like Linux's exec_mm_release: robust futexes and set_tid_address are about the
    // old program's memory.
    let (tid, clear_tid, robust) = with_current(|p| (p.pid, core::mem::take(&mut p.clear_child_tid), core::mem::take(&mut p.robust_list)));
    if robust != 0 { crate::futex::exit_robust_list(robust, tid as u32); }
    if clear_tid != 0 && syscall::write_user(clear_tid, 0u32).is_ok() { crate::futex::wake_any(clear_tid, 1); }
    crate::compat::release_scratch();
    let strace = envp.iter().find_map(|e| match e.as_str() { "KELLOS_STRACE=1" => Some(1u8), "KELLOS_STRACE=2" => Some(2), _ => None }).unwrap_or(0);
    if strace != 0 { syscall::STRACE_USED.store(true, Ordering::Relaxed); }
    let new_l4 = loaded.mm.l4;
    let new_abi = loaded.abi;
    let (new_frame, new_is32) = (loaded.frame(), loaded.is32());
    let (old, fx_init, _closed, _old_exe, _old_fds, vfork) = with_sched(|s| {
        let fx_init = s.fx_init.clone();
        let c = current_pid();
        let p = s.procs.get_mut(&c).unwrap();
        p.name = basename(path);
        if secure || p.cred.acting() != new_cred.acting() { p.pdeath_sig = 0; }
        p.cred = new_cred;
        p.caps = new_caps;
        p.strace = p.strace.max(strace);
        // The new program's personality, for this and every later syscall.
        p.abi = new_abi;
        this_cpu().abi.store(new_abi as u8, Ordering::Relaxed);
        p.sig.exec_reset();
        p.cmdline = cmdline_of(&argv);
        p.exe = path.to_string();
        let old_exe = p.exe_path.replace(exe_path);
        // A descriptor table shared with another process (clone(CLONE_FILES)) is
        // copied first, like Linux's unshare_files.
        let old_fds = (Arc::strong_count(&p.fds) > 1).then(|| {
            let copy = new_fd_table(p.fds.lock().clone());
            core::mem::replace(&mut p.fds, copy)
        });
        let mut closed = Vec::new(); // dropped after the lock: closing may wake tasks
        for fd in p.fds.lock().iter_mut() {
            if fd.as_ref().is_some_and(|f| f.cloexec) { closed.push(fd.take()); }
        }
        let old = p.space.replace(loaded.mm);
        (old, fx_init, closed, old_exe, old_fds, p.vfork_done.take())
    });
    // A vfork parent may run again: we no longer use its memory.
    if let Some(v) = vfork { v.complete(); }
    crate::tlb::load_cr3(new_l4);
    drop(old); // the old program's memory
    crate::compat::seg::set_current(&crate::compat::seg::Segs::new_program(new_is32));
    fxrstor(&fx_init);
    *frame = new_frame;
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
