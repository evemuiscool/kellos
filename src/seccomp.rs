//! seccomp: a process gives up system calls for good (seccomp(2), PR_SET_SECCOMP).
//!
//! In filter mode every system call is first judged by the thread's filters, classic BPF
//! programs over the call's number and arguments (`bpf`). Filters are only ever added:
//! they form a chain, newest first, shared with the threads and processes cloned later and
//! kept by execve; all of them run and the strictest verdict counts. Strict mode allows
//! read, write, exit and rt_sigreturn. Browser sandboxes (Firefox, Chromium) are built on
//! filters whose verdict is SECCOMP_RET_TRAP: the SIGSYS handler asks a broker process to
//! do the call instead (`signal::deliver_sigsys`).
//!
//! The system call entry only looks at `PerCpu::seccomp`, whether the running task has any
//! of this, set with `current` on a context switch and here. The state itself
//! (`Process::seccomp`) is changed under SCHED only, because SECCOMP_FILTER_FLAG_TSYNC
//! changes other threads' too; clone copies it in the same critical section that makes the
//! new thread visible, so no thread can slip past a TSYNC.
//!
//! Not supported: user notification (no listener can exist, so such a verdict is ENOSYS,
//! like Linux without one) and ptrace verdicts (the same).
use crate::bpf::{self, Insn};
use crate::process::{self, Process};
use crate::sync::percpu;
use crate::syscall::errno::*;
use crate::signal::SIGSYS;
use crate::syscall::{self, SyscallFrame, SysResult};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
/// What calls made with `int 0x80` through the Linux i386 table are judged as.
pub const AUDIT_ARCH_I386: u32 = 0x4000_0003;
const CAP_SYS_ADMIN: u64 = 1 << 21;

/// Most instructions in a chain, each earlier filter counting 4 extra (Linux's MAX_INSNS_PER_PATH).
const MAX_CHAIN_INSNS: usize = 32768;

// Verdicts: the action in the upper half, its data in the lower. As an i32, stricter is less.
const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_KILL_THREAD: u32 = 0;
const RET_TRAP: u32 = 0x0003_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const RET_USER_NOTIF: u32 = 0x7fc0_0000;
const RET_TRACE: u32 = 0x7ff0_0000;
const RET_LOG: u32 = 0x7ffc_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ACTION: u32 = 0xffff_0000;
const RET_DATA: u32 = 0x0000_ffff;

pub const MODE_STRICT: u8 = 1;
pub const MODE_FILTER: u8 = 2;

/// One installed filter and the ones before it.
pub struct Filter {
    prog: Vec<Insn>,
    prev: Option<Arc<Filter>>,
    /// Instructions in the chain from here on, with Linux's 4 extra per filter.
    chain_insns: usize,
}

impl Drop for Filter {
    /// Free a chain in a loop: thousands of nested drops would overflow a kernel stack.
    fn drop(&mut self) {
        let mut next = self.prev.take();
        while let Some(mut f) = next.and_then(Arc::into_inner) { next = f.prev.take(); }
    }
}

/// A task's seccomp state (`Process::seccomp`).
#[derive(Clone, Default)]
pub struct Seccomp {
    /// 0: off, MODE_STRICT or MODE_FILTER (what /proc/<pid>/status shows).
    pub mode: u8,
    filter: Option<Arc<Filter>>,
}

fn chain(f: &Option<Arc<Filter>>) -> impl Iterator<Item = &Arc<Filter>> {
    core::iter::successors(f.as_ref(), |f| f.prev.as_ref())
}

impl Seccomp {
    /// How many filters there are.
    pub fn filters(&self) -> usize { chain(&self.filter).count() }
}

/// What to do with a system call.
pub enum Verdict {
    Allow,
    /// Don't do it; return this errno (0: success).
    Errno(i64),
    /// Don't do it; send SIGSYS.
    Trap(Trap),
}

/// What SIGSYS reports: si_errno, si_syscall, si_arch.
#[derive(Clone, Copy)]
pub struct Trap { pub data: u16, pub nr: u32, pub arch: u32 }

/// Judge the system call in `f` (made with `syscall`; `compat` has the others).
pub fn check(f: &SyscallFrame) -> Verdict {
    // Filters are written for the Linux numbers, which are also the handlers' numbers: a
    // Kellos program is judged by the handler its call would reach.
    let nr = match crate::abi::current() {
        crate::abi::Abi::Linux => f.rax,
        crate::abi::Abi::Kellos => crate::abi::kellos::handler(f.rax).unwrap_or(f.rax),
    };
    judge(nr, AUDIT_ARCH_X86_64, f.rcx, [f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9])
}

/// Judge call `nr` of `arch` (they number differently: a filter must look at both), made
/// at `ip`. Doesn't return if the verdict is to kill. Only called when
/// `PerCpu::seccomp` is set.
pub fn judge(nr: u64, arch: u32, ip: u64, args: [u64; 6]) -> Verdict {
    let sc = process::with_current(|p| p.seccomp.clone());
    let verdict = match sc.mode {
        0 => RET_ALLOW,
        // read, write, exit, sigreturn, rt_sigreturn
        MODE_STRICT if arch == AUDIT_ARCH_I386 => if matches!(nr, 3 | 4 | 1 | 119 | 173) { RET_ALLOW } else { RET_KILL_THREAD },
        MODE_STRICT => match nr {
            syscall::nr::READ | syscall::nr::WRITE | syscall::nr::EXIT | syscall::nr::RT_SIGRETURN => RET_ALLOW,
            _ => RET_KILL_THREAD,
        },
        _ => {
            let mut d: bpf::Data = [0; 16];
            d[0] = nr as u32;
            d[1] = arch;
            for (i, v) in core::iter::once(ip).chain(args).enumerate() {
                d[2 + 2 * i] = v as u32;
                d[3 + 2 * i] = (v >> 32) as u32;
            }
            // Of equally strict verdicts the newest filter's counts (its data).
            chain(&sc.filter).map(|f| bpf::run(&f.prog, &d))
                .reduce(|a, b| if ((b & RET_ACTION) as i32) < ((a & RET_ACTION) as i32) { b } else { a })
                .unwrap_or(RET_KILL_PROCESS)
        }
    };
    drop(sc); // killing never returns
    let data = verdict & RET_DATA;
    match verdict & RET_ACTION {
        RET_ALLOW => Verdict::Allow,
        RET_LOG => { log("logged", nr); Verdict::Allow }
        RET_TRACE | RET_USER_NOTIF => Verdict::Errno(ENOSYS),
        RET_ERRNO => Verdict::Errno(data.min(4095) as i64),
        RET_TRAP => Verdict::Trap(Trap { data: data as u16, nr: nr as u32, arch }),
        RET_KILL_THREAD => { log("thread killed", nr); process::exit_thread(process::signaled(SIGSYS)) }
        // RET_KILL_PROCESS, and actions that don't exist.
        _ => { log("killed", nr); process::exit_current(process::signaled(SIGSYS)) }
    }
}

fn log(what: &str, nr: u64) {
    let (pid, name) = process::with_current(|p| (p.pid, p.name.clone()));
    crate::serial_println!("[seccomp] pid {} ({}) {}: syscall {}", pid, name, what, nr);
}

// ---------------- system calls ----------------

/// seccomp(op, flags, args).
pub fn sys_seccomp(op: u64, flags: u64, args: u64) -> SysResult {
    const SET_MODE_STRICT: u32 = 0;
    const SET_MODE_FILTER: u32 = 1;
    const GET_ACTION_AVAIL: u32 = 2;
    match op as u32 {
        SET_MODE_STRICT if flags as u32 == 0 && args == 0 => set_strict(),
        SET_MODE_FILTER => set_filter(flags as u32, args),
        GET_ACTION_AVAIL if flags as u32 == 0 => match syscall::read_user::<u32>(args)? {
            RET_KILL_PROCESS | RET_KILL_THREAD | RET_TRAP | RET_ERRNO | RET_LOG | RET_ALLOW => Ok(0),
            _ => Err(EOPNOTSUPP),
        },
        _ => Err(EINVAL),
    }
}

/// prctl(option, ...): the seccomp options. None for the others.
pub fn prctl(option: u64, a: [u64; 4]) -> Option<SysResult> {
    const PR_GET_SECCOMP: u32 = 21;
    const PR_SET_SECCOMP: u32 = 22;
    const PR_SET_NO_NEW_PRIVS: u32 = 38;
    const PR_GET_NO_NEW_PRIVS: u32 = 39;
    Some(match option as u32 {
        PR_GET_SECCOMP => Ok(process::with_current(|p| p.seccomp.mode) as u64),
        PR_SET_SECCOMP => match a[0] {
            1 => set_strict(),
            2 => set_filter(0, a[1]),
            _ => Err(EINVAL),
        },
        // There is no way to gain privileges by execve here (set-user-ID bits are not
        // acted on), so the promise only has to be remembered.
        PR_SET_NO_NEW_PRIVS if a == [1, 0, 0, 0] => { process::with_current(|p| p.no_new_privs = true); Ok(0) }
        PR_GET_NO_NEW_PRIVS if a == [0; 4] => Ok(process::with_current(|p| p.no_new_privs) as u64),
        PR_SET_NO_NEW_PRIVS | PR_GET_NO_NEW_PRIVS => Err(EINVAL),
        _ => return None,
    })
}

/// Give `p` a state, and tell the CPU it is running on, if any. Under SCHED.
fn set(p: &mut Process, new: Seccomp) {
    p.seccomp = new;
    let cpu = percpu::cpu(p.cpu);
    if cpu.current.load(Ordering::Relaxed) == p.pid { cpu.seccomp.store(true, Ordering::Relaxed); }
}

fn set_strict() -> SysResult {
    process::with_current(|p| {
        if p.seccomp.mode == MODE_FILTER { return Err(EINVAL); }
        set(p, Seccomp { mode: MODE_STRICT, filter: None });
        Ok(0)
    })
}

/// Add a filter (`struct sock_fprog` at `uprog`) to the calling thread, or with TSYNC to
/// every thread of the process.
fn set_filter(flags: u32, uprog: u64) -> SysResult {
    const TSYNC: u32 = 1;
    const LOG: u32 = 2; // log verdicts other than allow: kills are always logged
    const SPEC_ALLOW: u32 = 4; // no speculation mitigations to turn off
    const TSYNC_ESRCH: u32 = 16;
    if flags & !(TSYNC | LOG | SPEC_ALLOW | TSYNC_ESRCH) != 0 { return Err(EINVAL); }
    // Programs probe for support with a null pointer and expect EFAULT.
    let [len, ptr]: [u64; 2] = syscall::read_user(uprog)?;
    let len = len as u16 as usize;
    if len == 0 || len > bpf::MAX_INSNS { return Err(EINVAL); }
    // Without no_new_privs a filter could mislead a more privileged program run later.
    if !process::with_current(|p| p.no_new_privs || p.caps[0] & CAP_SYS_ADMIN != 0) { return Err(EACCES); }
    let prog: Vec<Insn> = syscall::user_bytes(ptr, 8 * len as u64)?.chunks_exact(8).map(|b| Insn {
        code: u16::from_le_bytes([b[0], b[1]]), jt: b[2], jf: b[3],
        k: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
    }).collect();
    if !bpf::check(&prog) { return Err(EINVAL); }

    process::with_sched(|s| {
        let me = process::current_pid();
        let p = &s.procs[&me];
        if p.seccomp.mode == MODE_STRICT { return Err(EINVAL); }
        let (tgid, nnp, prev) = (p.tgid, p.no_new_privs, p.seccomp.filter.clone());
        let total = prog.len() + prev.as_ref().map_or(0, |f| f.chain_insns);
        if total > MAX_CHAIN_INSNS { return Err(ENOMEM); }
        let chain_insns = total + 4;
        let others: Vec<process::Pid> = if flags & TSYNC == 0 { Vec::new() } else {
            s.group_threads(tgid).into_iter().filter(|&t| t != me).collect()
        };
        // A thread can be moved to our filters if it has none but ours.
        for t in &others {
            let q = &s.procs[t].seccomp;
            let ours = match &q.filter {
                None => q.mode == 0,
                Some(qf) => chain(&prev).any(|f| Arc::ptr_eq(f, qf)),
            };
            if !ours { return if flags & TSYNC_ESRCH != 0 { Err(ESRCH) } else { Ok(*t) }; }
        }
        let new = Seccomp { mode: MODE_FILTER, filter: Some(Arc::new(Filter { prog, prev, chain_insns })) };
        for t in &others {
            let q = s.procs.get_mut(t).unwrap();
            set(q, new.clone());
            q.no_new_privs |= nnp;
        }
        set(s.procs.get_mut(&me).unwrap(), new);
        Ok(0)
    })
}
