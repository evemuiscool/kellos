//! Processes and the preemptive round-robin scheduler.
//!
//! Every user process has its own kernel stack. A process enters the kernel through a
//! syscall or an interrupt, and the kernel switches between processes by switching
//! kernel stacks (`switch`). The timer interrupt preempts processes running in ring 3;
//! kernel code is never preempted, only blocks voluntarily (`block`).
//!
//! Pid 0 is the boot thread: it runs the async executor (status bar, init supervisor)
//! and is the idle thread, halting the CPU when nothing else can run.
//!
//! Address space layout (per process):
//!   0x0000_0000..0x4000_0000      first GiB: unmapped (null-pointer guard)
//!   0x4000_0000..0x80_0000_0000   user space, private to the process (~511 GiB)
//!     0x4040_0000                 programs are linked here (< 2 GiB for the small code model)
//!     0x10_0000_0000              mmap() region
//!     0x7F_FFFF_F000              top of the user stack (guard page above)
//!   higher half                   physical memory map, heap, kernel stack (shared)
//!
//! Each process has its own PML4 and its own PML3 for slot 0 (entries 1..512 belong to the
//! process; entry 0 stays empty). The kernel lives entirely in the higher half.
use crate::elf::{self, PF_W, PF_X};
use crate::fs::{self, FileRef};
use crate::memory::{self, Memory};
use crate::syscall::errno::*;
use crate::syscall::{self, SyscallFrame};
use crate::task::executor::EXECUTOR_HAS_WORK;
use crate::{gdt, serial_println};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::SpinLock;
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
const KSTACK_SIZE: usize = 64 * 1024;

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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    Tty,
    /// Terminal input or this tick, whichever comes first (VTIME).
    TtyUntil(u64),
    Sleep(u64),
    Child,
    /// Socket activity: (network generation seen, deadline tick).
    Net(u64, u64),
    /// Any pipe activity since this generation.
    Pipe(u64),
    /// pause / sigsuspend: only a signal wakes us.
    Signal,
    /// Stopped by job control: only SIGCONT or SIGKILL wakes us.
    Stopped,
    /// A wait queue (sync::waitqueue): woken explicitly, by a signal if interruptible,
    /// or at the deadline (ns).
    Event { interruptible: bool, deadline: u64 },
    /// poll/select: terminal input, pipe or network activity, or the deadline.
    /// `net` says whether any polled fd is a socket.
    Poll { pipe_gen: u64, net_gen: Option<u64>, deadline: u64 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State { Runnable, Blocked(Wait), Zombie(i32) }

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
struct KStack(Box<[u128]>);

impl KStack {
    fn new() -> Self { KStack(vec![0u128; KSTACK_SIZE / 16].into_boxed_slice()) }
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
    kernel_rsp: u64,
    kstack: Option<KStack>,
    pub space: Option<AddressSpace>,
    fs_base: u64,
    fx: Box<FxArea>,
    pub fds: Vec<Option<Fd>>,
    pub cwd: String,
    /// Pending/blocked signals, handlers, alarm.
    pub sig: crate::signal::SigState,
    /// argv joined with NULs (/proc/<pid>/cmdline) and the program path (/proc/<pid>/exe).
    pub cmdline: Vec<u8>,
    pub exe: String,
    /// Timer ticks spent running this process, and the tick it was created.
    pub cpu_ticks: u64,
    pub start_tick: u64,
    pub umask: u32,
    /// wake_up_process() was called since the last prepare_sleep.
    woken: bool,
}

fn cmdline_of(argv: &[String]) -> Vec<u8> {
    let mut v = Vec::new();
    for a in argv { v.extend_from_slice(a.as_bytes()); v.push(0); }
    v
}

/// What /proc shows about a process.
pub struct ProcInfo {
    pub pid: Pid, pub ppid: Pid, pub pgid: Pid, pub state: char, pub name: String,
    pub cmdline: Vec<u8>, pub exe: String, pub cpu_ticks: u64, pub start_tick: u64, pub mem_kb: u64,
}

pub fn proc_info(pid: Pid) -> Option<ProcInfo> { procs_info().into_iter().find(|p| p.pid == pid) }

pub fn procs_info() -> Vec<ProcInfo> {
    with_sched(|s| {
        s.procs.values().map(|p| ProcInfo {
            pid: p.pid, ppid: p.ppid, pgid: p.pgid,
            state: match p.state {
                _ if p.pid == s.current => 'R',
                State::Runnable => 'R',
                State::Blocked(_) => 'S',
                State::Zombie(_) => 'Z',
            },
            name: p.name.clone(), cmdline: p.cmdline.clone(), exe: p.exe.clone(),
            cpu_ticks: p.cpu_ticks, start_tick: p.start_tick,
            mem_kb: p.space.as_ref().map(|sp| (sp.brk - sp.brk_start + (sp.mmap_next - MMAP_BASE)) / 1024).unwrap_or(0),
        }).collect()
    })
}

/// From the timer interrupt: charge this tick to whoever is running.
pub fn account_tick() {
    if let Some(s) = SCHED.try_lock().as_mut().and_then(|g| g.as_mut()) {
        let c = s.current;
        if let Some(p) = s.procs.get_mut(&c) { p.cpu_ticks += 1; }
    }
}

pub struct Scheduler {
    pub procs: BTreeMap<Pid, Box<Process>>,
    pub current: Pid,
    kernel_l4: PhysFrame,
    fx_init: Box<FxArea>,
}

static SCHED: SpinLock<Option<Scheduler>> = SpinLock::new(None);
static NEXT_PID: AtomicU64 = AtomicU64::new(1);
/// The pid of /bin/sh started at boot; orphans are re-parented to it.
pub static INIT_PID: AtomicU64 = AtomicU64::new(0);

/// Lock the scheduler (an IRQ-saving spinlock: the timer/keyboard handlers use it too).
pub fn with_sched<R>(f: impl FnOnce(&mut Scheduler) -> R) -> R {
    f(SCHED.lock().as_mut().expect("process::init not called"))
}

pub fn with_current<R>(f: impl FnOnce(&mut Process) -> R) -> R {
    with_sched(|s| { let c = s.current; f(s.procs.get_mut(&c).unwrap()) })
}

pub fn current_pid() -> Pid {
    SCHED.lock().as_ref().map(|s| s.current).unwrap_or(0)
}

// ---------------- sleeping (the interface sync::waitqueue uses) ----------------

/// Can the current context sleep through the scheduler? (Not before `init`.)
pub fn sched_running() -> bool {
    // Pid 0 runs the executor and idles by polling; it never sleeps on a queue.
    SCHED.lock().as_ref().is_some_and(|s| s.current != 0)
}

/// Mark the current task sleeping (on a wait queue it has just joined).
pub fn prepare_sleep(interruptible: bool, deadline_ns: Option<u64>) {
    with_current(|p| {
        p.woken = false;
        p.state = State::Blocked(Wait::Event { interruptible, deadline: deadline_ns.unwrap_or(u64::MAX) });
    });
}

/// Give up the CPU unless we were woken since `prepare_sleep`.
pub fn sleep() {
    if with_current(|p| !p.woken) { block_current(); }
}

/// Back to running (after a wait).
pub fn finish_sleep() {
    with_current(|p| { p.state = State::Runnable; p.woken = false; });
}

/// Make a sleeping task runnable. Any context.
pub fn wake_up_process(pid: Pid) -> bool {
    match SCHED.lock().as_mut().and_then(|s| s.procs.get_mut(&pid)) {
        Some(p) if !matches!(p.state, State::Zombie(_)) => { p.woken = true; true }
        _ => false,
    }
}

/// Does the current task have a signal to act on?
pub fn signal_pending() -> bool {
    with_current(|p| p.sig.deliverable() != 0)
}

pub fn init() {
    let mut fx = Box::new(FxArea([0; 512]));
    let mxcsr: u32 = 0x1F80; // Linux default: all FP exceptions masked
    unsafe { core::arch::asm!("fninit", "ldmxcsr [{}]", in(reg) &mxcsr, options(nostack)) };
    fxsave(&mut fx);
    let idle = Process {
        pid: 0, ppid: 0, pgid: 0, name: "kernel".to_string(), state: State::Runnable,
        kernel_rsp: 0, kstack: None, space: None, fs_base: 0, fx: fx.clone(),
        fds: Vec::new(), cwd: "/".to_string(), sig: crate::signal::SigState::ignore_all(),
        cmdline: b"kernel".to_vec(), exe: String::new(), cpu_ticks: 0, start_tick: 0, umask: 0o022, woken: false,
    };
    let kernel_l4 = memory::with(|m| m.kernel_l4);
    let mut procs = BTreeMap::new();
    procs.insert(0, Box::new(idle));
    *SCHED.lock() = Some(Scheduler { procs, current: 0, kernel_l4, fx_init: fx });
}

impl Scheduler {
    fn can_run(&self, pid: Pid) -> bool {
        let p = &self.procs[&pid];
        if pid == 0 { return EXECUTOR_HAS_WORK.load(Ordering::Relaxed); }
        match p.state {
            State::Runnable => true,
            State::Zombie(_) => false,
            State::Blocked(Wait::Stopped) => !p.sig.stopped || p.sig.pending & crate::signal::bit(SIGKILL) != 0,
            State::Blocked(Wait::Event { interruptible, deadline }) => {
                p.woken || (interruptible && p.sig.deliverable() != 0) || crate::time::monotonic_ns() >= deadline
            }
            State::Blocked(_) if p.sig.deliverable() != 0 => true,
            State::Blocked(Wait::Signal) => false,
            State::Blocked(Wait::Tty) => crate::tty::has_input(),
            State::Blocked(Wait::TtyUntil(t)) => crate::tty::has_input() || crate::task::timer::ticks() >= t,
            State::Blocked(Wait::Sleep(deadline)) => crate::task::timer::ticks() >= deadline,
            State::Blocked(Wait::Pipe(gen)) => crate::pipe::changed_since(gen),
            State::Blocked(Wait::Poll { pipe_gen, net_gen, deadline }) => {
                crate::tty::has_input() || crate::pipe::changed_since(pipe_gen)
                    || net_gen.is_some_and(crate::net::maybe_ready) || crate::task::timer::ticks() >= deadline
            }
            State::Blocked(Wait::Net(gen, deadline)) => {
                crate::net::maybe_ready(gen) || crate::task::timer::ticks() >= deadline
            }
            State::Blocked(Wait::Child) => {
                let mut kids = self.procs.values().filter(|c| c.ppid == pid && c.pid != 0).peekable();
                kids.peek().is_none() || kids.any(|c| matches!(c.state, State::Zombie(_))
                    || c.sig.stop_report.is_some() || c.sig.cont_report)
            }
        }
    }

    /// Round-robin: the next process after `current` that can run, else pid 0 (idle).
    fn pick_next(&self) -> Pid {
        let cur = self.current;
        self.procs
            .range(cur + 1..)
            .chain(self.procs.range(..=cur))
            .map(|(&p, _)| p)
            .find(|&p| self.can_run(p))
            .unwrap_or(0)
    }
}

/// Is any user process ready to run? (Used by pid 0 to decide between yielding and `hlt`.)
pub fn others_runnable() -> bool {
    interrupts::without_interrupts(|| match SCHED.lock().as_ref() {
        Some(s) => s.procs.keys().any(|&p| p != 0 && s.can_run(p)),
        None => false,
    })
}

fn set_kernel_stack(top: u64) {
    gdt::set_rsp0(VirtAddr::new(top));
    syscall::set_kernel_stack(top);
}

/// Switch to the next runnable process (may return immediately if that's us).
pub fn schedule() {
    let enabled = interrupts::are_enabled();
    interrupts::disable();
    let switch_to = {
        let mut guard = SCHED.lock();
        let s = guard.as_mut().expect("process::init not called");
        let next = s.pick_next();
        let prev = s.current;
        if next == prev {
            let p = s.procs.get_mut(&prev).unwrap();
            if let State::Blocked(_) = p.state { p.state = State::Runnable; }
            None
        } else {
            let p = s.procs.get_mut(&prev).unwrap();
            p.fs_base = FsBase::read().as_u64();
            fxsave(&mut p.fx);
            let save: *mut u64 = &mut p.kernel_rsp;

            let kernel_l4 = s.kernel_l4;
            let n = s.procs.get_mut(&next).unwrap();
            if let State::Blocked(_) = n.state { n.state = State::Runnable; }
            fxrstor(&n.fx);
            FsBase::write(VirtAddr::new(n.fs_base));
            let l4 = n.space.as_ref().map(|sp| sp.l4).unwrap_or(kernel_l4);
            let (cur_l4, flags) = Cr3::read();
            if cur_l4 != l4 { unsafe { Cr3::write(l4, flags) }; }
            if let Some(k) = &n.kstack { set_kernel_stack(k.top()); }
            let load = n.kernel_rsp;
            s.current = next;
            Some((save, load))
        }
    };
    if let Some((save, load)) = switch_to {
        unsafe { switch(save, load) };
    }
    if enabled { interrupts::enable(); }
}

/// Mark the current process blocked and run something else until it's woken.
/// Callers loop: wake-ups are hints, the condition must be re-checked.
pub fn block(w: Wait) {
    interrupts::disable();
    with_current(|p| p.state = State::Blocked(w));
    schedule();
    // If nothing else could run we come straight back, maybe for a wake-up that turns
    // out to be spurious. Open a short interrupt window so pending IRQs (the timer,
    // which drives everything else) are always serviced: a caller that loops on
    // block() can then never starve the system with interrupts off.
    interrupts::enable();
    x86_64::instructions::nop();
    interrupts::disable();
}

/// Run something else; the current task's state was set by `prepare_sleep`.
fn block_current() {
    let enabled = interrupts::are_enabled();
    interrupts::disable();
    schedule();
    interrupts::enable();
    x86_64::instructions::nop();
    if !enabled { interrupts::disable(); }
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

/// First code a new process runs in the kernel: restore its user registers from the
/// `SyscallFrame` at the top of its kernel stack and drop to ring 3.
#[unsafe(naked)]
unsafe extern "C" fn user_entry_trampoline() -> ! {
    core::arch::naked_asm!(
        "pop rax", "pop rdi", "pop rsi", "pop rdx", "pop r10", "pop r8", "pop r9",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "pop r11", "pop rcx", "pop rsp",
        "sysretq",
    );
}

// ---------------- signals & exit ----------------

/// Deliver `sig` to every live user process matching `pred`.
/// Returns (processes matched, processes that will act on it).
pub fn signal_where(sig: u8, pred: impl Fn(&Process) -> bool) -> (usize, usize) {
    with_sched(|s| {
        let (mut matched, mut delivered) = (0, 0);
        for p in s.procs.values_mut() {
            if p.pid == 0 || matches!(p.state, State::Zombie(_)) || !pred(p) { continue; }
            matched += 1;
            if crate::signal::post(p, sig) { delivered += 1; }
        }
        (matched, delivered)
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
    let (pid, space) = with_sched(|s| {
        let cur = s.current;
        assert!(cur != 0, "pid 0 tried to exit");
        let init = INIT_PID.load(Ordering::Relaxed);
        let new_parent = if init != cur && s.procs.contains_key(&init) { init } else { 0 };
        for p in s.procs.values_mut() {
            if p.ppid == cur {
                p.ppid = new_parent;
                // Orphaned stopped job: nobody is left to `fg` it (Linux: SIGHUP + SIGCONT).
                if p.sig.stopped {
                    crate::signal::post(p, crate::signal::SIGHUP);
                    crate::signal::post(p, crate::signal::SIGCONT);
                }
            }
        }
        let p = s.procs.get_mut(&cur).unwrap();
        p.state = State::Zombie(wstatus);
        p.fds.clear();
        p.sig.alarm = None;
        let (space, parent) = (p.space.take(), p.ppid);
        if let Some(pp) = s.procs.get_mut(&parent) { crate::signal::post(pp, crate::signal::SIGCHLD); }
        (cur, space)
    });
    if let Some(space) = space {
        memory::with(|m| {
            let (_, flags) = Cr3::read();
            unsafe { Cr3::write(m.kernel_l4, flags) };
            destroy_address_space(m, space.l4);
        });
    }
    serial_println!("[proc] pid {} exited, wstatus {:#x}", pid, wstatus);
    schedule();
    unreachable!("a zombie was scheduled");
}

/// Remove a zombie and return its wait status.
pub fn try_reap(pid: Pid) -> Option<i32> {
    with_sched(|s| match s.procs.get(&pid)?.state {
        State::Zombie(st) => { s.procs.remove(&pid); Some(st) }
        _ => None,
    })
}

/// Reap zombies whose parent is the kernel (orphans, and processes the kernel spawned
/// that nobody waits for).
pub fn reap_orphans(except: Pid) {
    with_sched(|s| {
        let dead: Vec<Pid> = s.procs.values()
            .filter(|p| p.ppid == 0 && p.pid != 0 && p.pid != except && matches!(p.state, State::Zombie(_)))
            .map(|p| p.pid).collect();
        for pid in dead { s.procs.remove(&pid); }
    });
}

/// From pid 0: wait for `pid` to exit, letting other processes run meanwhile.
pub fn wait_blocking(pid: Pid) -> i32 {
    loop {
        if let Some(st) = try_reap(pid) { return st; }
        interrupts::disable();
        if others_runnable() { schedule(); interrupts::enable(); } else { interrupts::enable_and_hlt(); }
    }
}

/// wait4(): reap a child. `target`: -1/0 = any child, >0 = that pid, < -1 = that group.
pub const WNOHANG: u64 = 1;
pub const WUNTRACED: u64 = 2;
pub const WCONTINUED: u64 = 8;

/// Returns (pid, wait status, the child's CPU ticks); pid 0 with WNOHANG and nothing ready.
/// With WUNTRACED / WCONTINUED, stopped (status 0x7f | sig << 8) and continued (0xffff)
/// children are reported too, once each.
pub fn wait_child(target: i64, options: u64) -> Result<(Pid, i32, u64), i64> {
    let nohang = options & WNOHANG != 0;
    loop {
        let found = with_sched(|s| {
            let me = s.current;
            let mut any = false;
            let mut zombie = None;
            for p in s.procs.values_mut() {
                let matches = p.pid != 0 && p.ppid == me
                    && (target <= 0 && target >= -1 || p.pid as i64 == target || (target < -1 && p.pgid as i64 == -target));
                if !matches { continue; }
                any = true;
                if let State::Zombie(st) = p.state { zombie = Some((p.pid, st, p.cpu_ticks)); break; }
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
        })?;
        if let Some(r) = found { return Ok(r); }
        if nohang { return Ok((0, 0, 0)); }
        block(Wait::Child);
        if check_signals() { return Err(EINTR); }
    }
}

// ---------------- creating processes ----------------

fn basename(path: &str) -> String { path.rsplit('/').next().unwrap_or(path).to_string() }

/// Start `path` as a new process (child of the caller), with stdin/out/err on the tty.
pub fn spawn(path: &str, argv: &[&str]) -> Result<Pid, i64> {
    let exe = fs::read_executable("/", path)?;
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
    let tty = fs::open_tty();
    let stdio = Some(Fd { file: tty, cloexec: false });
    with_sched(|s| {
        let p = Process {
            pid, ppid: s.current, pgid: pid, name: basename(path), state: State::Runnable,
            kernel_rsp, kstack: Some(kstack),
            space: Some(AddressSpace { l4: loaded.l4, brk_start: loaded.brk, brk: loaded.brk, mmap_next: MMAP_BASE }),
            fs_base: 0, fx: s.fx_init.clone(),
            fds: vec![stdio.clone(), stdio.clone(), stdio],
            cwd: "/".to_string(), sig: crate::signal::SigState::new(),
            cmdline: cmdline_of(&argv), exe: path.to_string(), cpu_ticks: 0,
            start_tick: crate::task::timer::ticks(), umask: 0o022, woken: false,
        };
        s.procs.insert(pid, Box::new(p));
    });
    serial_println!("[proc] spawned pid {} ({})", pid, path);
    Ok(pid)
}

/// fork(): duplicate the current process. The child returns 0 from the syscall.
pub fn fork(frame: &SyscallFrame) -> Result<Pid, i64> {
    let (ppid, l4, brk_start, brk, mmap_next, fds, cwd, pgid, mut sig, name, cmdline, exe, umask) = with_current(|p| {
        let sp = p.space.as_ref().expect("fork from kernel thread");
        (p.pid, sp.l4, sp.brk_start, sp.brk, sp.mmap_next, p.fds.clone(), p.cwd.clone(), p.pgid, p.sig.clone(),
         p.name.clone(), p.cmdline.clone(), p.exe.clone(), p.umask)
    });
    sig.pending = 0;
    sig.alarm = None;
    sig.stopped = false;
    sig.stop_report = None;
    sig.cont_report = false;
    let child_l4 = memory::with(|m| clone_address_space(m, l4)).map_err(|_| ENOMEM)?;
    let mut fx = Box::new(FxArea([0; 512]));
    fxsave(&mut fx);
    let mut child_frame = *frame;
    child_frame.rax = 0;
    let mut kstack = KStack::new();
    let kernel_rsp = kstack.prepare(&child_frame);
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let p = Process {
        pid, ppid, pgid, name, state: State::Runnable, kernel_rsp, kstack: Some(kstack),
        space: Some(AddressSpace { l4: child_l4, brk_start, brk, mmap_next }),
        fs_base: FsBase::read().as_u64(), fx, fds, cwd, sig, cmdline, exe, umask,
        cpu_ticks: 0, start_tick: crate::task::timer::ticks(), woken: false,
    };
    with_sched(|s| s.procs.insert(pid, Box::new(p)));
    Ok(pid)
}

/// execve(): replace the current program. On success `frame` is rewritten so the
/// syscall "returns" to the new program's entry point.
pub fn execve(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>) -> Result<(), i64> {
    execve_depth(frame, path, argv, envp, 0)
}

fn execve_depth(frame: &mut SyscallFrame, path: &str, argv: Vec<String>, envp: Vec<String>, depth: u32) -> Result<(), i64> {
    let cwd = with_current(|p| p.cwd.clone());
    let exe = fs::read_executable(&cwd, path)?;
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
    let (old, fx_init) = with_sched(|s| {
        let fx_init = s.fx_init.clone();
        let c = s.current;
        let p = s.procs.get_mut(&c).unwrap();
        p.name = basename(path);
        p.sig.exec_reset();
        p.cmdline = cmdline_of(&argv);
        p.exe = fs::to_path(&fs::normalize(&cwd, path));
        for fd in p.fds.iter_mut() {
            if fd.as_ref().is_some_and(|f| f.cloexec) { *fd = None; }
        }
        let old = p.space.replace(AddressSpace { l4: loaded.l4, brk_start: loaded.brk, brk: loaded.brk, mmap_next: MMAP_BASE });
        (old, fx_init)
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
    with_sched(|s| {
        s.procs.values().map(|p| {
            let st = match p.state {
                _ if p.pid == s.current => 'R',
                State::Runnable => 'R',
                State::Blocked(_) => 'S',
                State::Zombie(_) => 'Z',
            };
            (p.pid, p.ppid, p.pgid, st, p.name.clone())
        }).collect()
    })
}

pub fn process_count() -> usize { with_sched(|s| s.procs.len() - 1) }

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
                let frame = m.alloc_zeroed_frame().ok_or("out of physical memory")?;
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
