//! Linux-compatible system calls (x86_64 ABI).
//!
//! User code runs `syscall` with the number in rax and arguments in
//! rdi, rsi, rdx, r10, r8, r9. The CPU jumps to `syscall_entry` (LSTAR) with
//! rcx = user rip and r11 = user rflags, still on the user stack; the stub switches to
//! the current process's kernel stack, saves registers and calls `dispatch`.
//! Results go back in rax; errors are -errno, exactly like Linux.
//!
//! See SYSCALLS.md for the list. Unknown calls return -ENOSYS and are logged to serial.
use crate::fs::{self, O_CLOEXEC};
use crate::process::{self, Fd, USER_END, USER_START};
use crate::task::timer;
use crate::{gdt, memory, serial_println, signal, tty};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::registers::control::{Cr3, Cr4, Cr4Flags};
use x86_64::registers::model_specific::{Efer, EferFlags, FsBase, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;
use x86_64::structures::paging::{mapper::TranslateResult, PageTableFlags as F, Translate};
use x86_64::VirtAddr;

/// Linux syscall numbers (arch/x86/entry/syscalls/syscall_64.tbl).
pub mod nr {
    pub const SENDFILE: u64 = 40;
    pub const SENDMSG: u64 = 46;
    pub const RECVMSG: u64 = 47;
    pub const READV: u64 = 19;
    pub const PREAD64: u64 = 17;
    pub const PWRITE64: u64 = 18;
    pub const POLL: u64 = 7;
    pub const SELECT: u64 = 23;
    pub const MREMAP: u64 = 25;
    pub const MADVISE: u64 = 28;
    pub const FLOCK: u64 = 73;
    pub const FSYNC: u64 = 74;
    pub const FDATASYNC: u64 = 75;
    pub const TRUNCATE: u64 = 76;
    pub const FTRUNCATE: u64 = 77;
    pub const FCHDIR: u64 = 81;
    pub const RENAME: u64 = 82;
    pub const LINK: u64 = 86;
    pub const SYMLINK: u64 = 88;
    pub const READLINK: u64 = 89;
    pub const CHMOD: u64 = 90;
    pub const FCHMOD: u64 = 91;
    pub const CHOWN: u64 = 92;
    pub const FCHOWN: u64 = 93;
    pub const LCHOWN: u64 = 94;
    pub const UMASK: u64 = 95;
    pub const GETTIMEOFDAY: u64 = 96;
    pub const GETRLIMIT: u64 = 97;
    pub const GETRUSAGE: u64 = 98;
    pub const SYSINFO: u64 = 99;
    pub const TIMES: u64 = 100;
    pub const SYSLOG: u64 = 103;
    pub const SETUID: u64 = 105;
    pub const SETGID: u64 = 106;
    pub const SETREUID: u64 = 113;
    pub const SETREGID: u64 = 114;
    pub const GETGROUPS: u64 = 115;
    pub const SETGROUPS: u64 = 116;
    pub const SETRESUID: u64 = 117;
    pub const GETRESUID: u64 = 118;
    pub const SETRESGID: u64 = 119;
    pub const GETRESGID: u64 = 120;
    pub const SETSID: u64 = 112;
    pub const GETSID: u64 = 124;
    pub const MKNOD: u64 = 133;
    pub const STATFS: u64 = 137;
    pub const FSTATFS: u64 = 138;
    pub const GETPRIORITY: u64 = 140;
    pub const SETPRIORITY: u64 = 141;
    pub const PRCTL: u64 = 157;
    pub const SETRLIMIT: u64 = 160;
    pub const SYNC: u64 = 162;
    pub const TIME: u64 = 201;
    pub const SCHED_GETAFFINITY: u64 = 204;
    pub const CLOCK_GETRES: u64 = 229;
    pub const CLOCK_NANOSLEEP: u64 = 230;
    pub const UTIMES: u64 = 235;
    pub const RENAMEAT: u64 = 264;
    pub const LINKAT: u64 = 265;
    pub const SYMLINKAT: u64 = 266;
    pub const READLINKAT: u64 = 267;
    pub const FCHMODAT: u64 = 268;
    pub const FACCESSAT: u64 = 269;
    pub const PSELECT6: u64 = 270;
    pub const PPOLL: u64 = 271;
    pub const UTIMENSAT: u64 = 280;
    pub const FCHOWNAT: u64 = 260;
    pub const FUTIMESAT: u64 = 261;
    pub const SYNCFS: u64 = 306;
    pub const PRLIMIT64: u64 = 302;
    pub const RENAMEAT2: u64 = 316;
    pub const FACCESSAT2: u64 = 439;
    pub const UTIME: u64 = 132;
    pub const MLOCK: u64 = 149;
    pub const GETCPU: u64 = 309;
    pub const WAITID: u64 = 247;
    pub const MEMBARRIER: u64 = 324;
    pub const RSEQ: u64 = 334;
    pub const SET_ROBUST_LIST: u64 = 273;
    pub const FUTEX: u64 = 202;
    pub const GETDENTS: u64 = 78;
    pub const RT_SIGRETURN: u64 = 15;
    pub const RT_SIGPENDING: u64 = 127;
    pub const RT_SIGSUSPEND: u64 = 130;
    pub const SIGALTSTACK: u64 = 131;
    pub const PAUSE: u64 = 34;
    pub const GETITIMER: u64 = 36;
    pub const ALARM: u64 = 37;
    pub const SETITIMER: u64 = 38;
    pub const TKILL: u64 = 200;
    pub const TGKILL: u64 = 234;
    pub const PIPE: u64 = 22;
    pub const PIPE2: u64 = 293;
    pub const SOCKET: u64 = 41;
    pub const CONNECT: u64 = 42;
    pub const SENDTO: u64 = 44;
    pub const RECVFROM: u64 = 45;
    pub const SHUTDOWN: u64 = 48;
    pub const LISTEN: u64 = 50;
    pub const ACCEPT: u64 = 43;
    pub const ACCEPT4: u64 = 288;
    pub const BIND: u64 = 49;
    pub const GETSOCKNAME: u64 = 51;
    pub const GETPEERNAME: u64 = 52;
    pub const SETSOCKOPT: u64 = 54;
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const OPEN: u64 = 2;
    pub const CLOSE: u64 = 3;
    pub const STAT: u64 = 4;
    pub const FSTAT: u64 = 5;
    pub const LSTAT: u64 = 6;
    pub const LSEEK: u64 = 8;
    pub const MMAP: u64 = 9;
    pub const MPROTECT: u64 = 10;
    pub const MUNMAP: u64 = 11;
    pub const BRK: u64 = 12;
    pub const RT_SIGACTION: u64 = 13;
    pub const RT_SIGPROCMASK: u64 = 14;
    pub const IOCTL: u64 = 16;
    pub const WRITEV: u64 = 20;
    pub const ACCESS: u64 = 21;
    pub const SCHED_YIELD: u64 = 24;
    pub const DUP: u64 = 32;
    pub const DUP2: u64 = 33;
    pub const NANOSLEEP: u64 = 35;
    pub const GETPID: u64 = 39;
    pub const CLONE: u64 = 56;
    pub const FORK: u64 = 57;
    pub const VFORK: u64 = 58;
    pub const EXECVE: u64 = 59;
    pub const EXIT: u64 = 60;
    pub const WAIT4: u64 = 61;
    pub const KILL: u64 = 62;
    pub const UNAME: u64 = 63;
    pub const FCNTL: u64 = 72;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const MKDIR: u64 = 83;
    pub const RMDIR: u64 = 84;
    pub const UNLINK: u64 = 87;
    pub const GETUID: u64 = 102;
    pub const GETGID: u64 = 104;
    pub const GETEUID: u64 = 107;
    pub const GETEGID: u64 = 108;
    pub const SETPGID: u64 = 109;
    pub const GETPPID: u64 = 110;
    pub const GETPGRP: u64 = 111;
    pub const GETPGID: u64 = 121;
    pub const ARCH_PRCTL: u64 = 158;
    pub const GETTID: u64 = 186;
    pub const GETDENTS64: u64 = 217;
    pub const SET_TID_ADDRESS: u64 = 218;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const EXIT_GROUP: u64 = 231;
    pub const OPENAT: u64 = 257;
    pub const MKDIRAT: u64 = 258;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const DUP3: u64 = 292;
    pub const GETRANDOM: u64 = 318;
}

/// errno values (include/uapi/asm-generic/errno-base.h).
pub mod errno {
    pub const ENOENT: i64 = 2;
    pub const ESRCH: i64 = 3;
    pub const E2BIG: i64 = 7;
    pub const ENOEXEC: i64 = 8;
    pub const EBADF: i64 = 9;
    pub const ECHILD: i64 = 10;
    pub const ENOMEM: i64 = 12;
    pub const EACCES: i64 = 13;
    pub const EFAULT: i64 = 14;
    pub const EEXIST: i64 = 17;
    pub const ENOTDIR: i64 = 20;
    pub const EISDIR: i64 = 21;
    pub const EINVAL: i64 = 22;
    pub const EMFILE: i64 = 24;
    pub const ENOTTY: i64 = 25;
    pub const EIO: i64 = 5;
    pub const ESPIPE: i64 = 29;
    pub const EPERM: i64 = 1;
    pub const ERANGE: i64 = 34;
    pub const ENAMETOOLONG: i64 = 36;
    pub const ENOSYS: i64 = 38;
    pub const ENOTEMPTY: i64 = 39;
    pub const EBUSY: i64 = 16;
    pub const EINTR: i64 = 4;
    pub const EAGAIN: i64 = 11;
    pub const ENOTSOCK: i64 = 88;
    pub const EDESTADDRREQ: i64 = 89;
    pub const EMSGSIZE: i64 = 90;
    pub const EPROTONOSUPPORT: i64 = 93;
    pub const EOPNOTSUPP: i64 = 95;
    pub const EAFNOSUPPORT: i64 = 97;
    pub const EADDRINUSE: i64 = 98;
    pub const ENETUNREACH: i64 = 101;
    pub const ECONNRESET: i64 = 104;
    pub const EISCONN: i64 = 106;
    pub const ENOTCONN: i64 = 107;
    pub const ETIMEDOUT: i64 = 110;
    pub const ECONNREFUSED: i64 = 111;
    pub const EHOSTUNREACH: i64 = 113;
    pub const EALREADY: i64 = 114;
    pub const EPIPE: i64 = 32;
    pub const ELOOP: i64 = 40;
    pub const ENOSPC: i64 = 28;
    pub const EXDEV: i64 = 18;
    pub const EROFS: i64 = 30;
    pub const ENXIO: i64 = 6;
    pub const ENOTBLK: i64 = 15;
    pub const ENODEV: i64 = 19;
    pub const ETXTBSY: i64 = 26;
    pub const EFBIG: i64 = 27;
    pub const EMLINK: i64 = 31;
    pub const EOVERFLOW: i64 = 75;
    /// Kernel-internal (never seen by user space): a sleep was interrupted by a signal
    /// with a handler. Restart the call after the handler if it has SA_RESTART, else EINTR.
    pub const ERESTARTSYS: i64 = 512;
    /// Kernel-internal: EINTR if a handler runs, restart transparently otherwise.
    pub const ERESTARTNOHAND: i64 = 514;
}
use errno::*;

type SysResult = Result<u64, i64>;

/// Register state saved by `syscall_entry`, lowest address first.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SyscallFrame {
    pub rax: u64, pub rdi: u64, pub rsi: u64, pub rdx: u64, pub r10: u64, pub r8: u64, pub r9: u64,
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64, pub rbx: u64, pub rbp: u64,
    pub r11: u64, pub rcx: u64, pub user_rsp: u64,
}

/// Top of the current process's kernel stack (updated on every context switch).
// UP-only: the syscall entry stub switches stacks through these two globals before it
// can touch anything per-CPU. With several CPUs they must live in a per-CPU area
// reached through GS (swapgs on entry), step 4e.
static mut KERNEL_STACK_TOP: u64 = 0;
static mut USER_RSP_SCRATCH: u64 = 0;

pub fn set_kernel_stack(top: u64) { unsafe { KERNEL_STACK_TOP = top } }

pub fn init() {
    unsafe {
        Efer::update(|f| f.insert(EferFlags::SYSTEM_CALL_EXTENSIONS));
        // SMAP would fault on every kernel access to user buffers; we validate pointers instead.
        if Cr4::read().contains(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION) {
            Cr4::update(|f| f.remove(Cr4Flags::SUPERVISOR_MODE_ACCESS_PREVENTION));
        }
    }
    let s = gdt::selectors();
    Star::write(s.user_code, s.user_data, s.kernel_code, s.kernel_data).expect("STAR layout");
    LStar::write(VirtAddr::new(syscall_entry as *const () as u64));
    // Interrupts stay off in the kernel until a syscall blocks (see process::schedule).
    SFMask::write(RFlags::INTERRUPT_FLAG | RFlags::DIRECTION_FLAG | RFlags::TRAP_FLAG);
}

#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    core::arch::naked_asm!(
        "mov [rip + {scratch}], rsp",
        "mov rsp, [rip + {kstack}]",
        "push qword ptr [rip + {scratch}]",
        "push rcx", "push r11",
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "push r9", "push r8", "push r10", "push rdx", "push rsi", "push rdi", "push rax",
        "mov rdi, rsp",
        "call {dispatch}",
        "add rsp, 8",
        "pop rdi", "pop rsi", "pop rdx", "pop r10", "pop r8", "pop r9",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "pop r11", "pop rcx",
        "pop rsp",
        "sysretq",
        scratch = sym USER_RSP_SCRATCH,
        kstack = sym KERNEL_STACK_TOP,
        dispatch = sym dispatch,
    );
}

pub static SYSCALL_COUNT: AtomicU64 = AtomicU64::new(0);

extern "C" fn dispatch(f: &mut SyscallFrame) -> u64 {
    SYSCALL_COUNT.fetch_add(1, Ordering::Relaxed);
    let (a0, a1, a2, a3, a4, a5) = (f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9);
    let r: SysResult = (|| -> SysResult { Ok(match f.rax {
        nr::POLL => sys_poll(a0, a1, if (a2 as i64) < 0 { None } else { Some(a2) }),
        nr::PPOLL => {
            let t = if a2 == 0 { None } else { let [sec, ns]: [u64; 2] = read_user(a2)?; Some(sec * 1000 + ns / 1_000_000) };
            sys_poll(a0, a1, t)
        }
        nr::SELECT => {
            let t = if a4 == 0 { None } else { let [sec, us]: [u64; 2] = read_user(a4)?; Some(sec * 1000 + us / 1000) };
            sys_select(a0, a1, a2, a3, t)
        }
        nr::PSELECT6 => {
            let t = if a4 == 0 { None } else { let [sec, ns]: [u64; 2] = read_user(a4)?; Some(sec * 1000 + ns / 1_000_000) };
            sys_select(a0, a1, a2, a3, t)
        }
        nr::READV => sys_readv(a0, a1, a2),
        nr::PREAD64 => sys_pread(a0, a1, a2, a3, false),
        nr::PWRITE64 => sys_pread(a0, a1, a2, a3, true),
        nr::FTRUNCATE => get_file(a0).and_then(|f| f.lock().truncate(a1)).map(|_| 0),
        nr::TRUNCATE => path_arg(AT_FDCWD, a0)
            .and_then(|(c, p)| fs::open(&c, &p, fs::O_WRONLY))
            .and_then(|f| f.lock().truncate(a1)).map(|_| 0),
        nr::FCHDIR => sys_fchdir(a0),
        nr::RENAME => sys_renameat(AT_FDCWD, a0, AT_FDCWD, a1),
        nr::RENAMEAT | nr::RENAMEAT2 => sys_renameat(a0 as i64, a1, a2 as i64, a3),
        nr::READLINK => sys_readlinkat(AT_FDCWD, a0, a1, a2),
        nr::READLINKAT => sys_readlinkat(a0 as i64, a1, a2, a3),
        nr::LINK | nr::LINKAT | nr::SYMLINK | nr::SYMLINKAT | nr::MKNOD => Err(EPERM), // no links on our filesystems (yet)
        nr::FACCESSAT | nr::FACCESSAT2 => path_arg(a0 as i64, a1).and_then(|(c, p)| fs::exists(&c, &p)).map(|_| 0),
        // Single user (root) and no permission bits enforced: these succeed without effect.
        nr::CHMOD | nr::FCHMOD | nr::CHOWN | nr::FCHOWN | nr::LCHOWN | nr::FCHMODAT | nr::FCHOWNAT
        | nr::UTIMENSAT | nr::UTIMES | nr::UTIME | nr::FUTIMESAT => Ok(0),
        nr::FSYNC | nr::FDATASYNC | nr::SYNC | nr::SYNCFS | nr::FLOCK | nr::MADVISE | nr::MLOCK => Ok(0), // ext2 writes through
        nr::SETUID | nr::SETGID | nr::SETREUID | nr::SETREGID | nr::SETRESUID | nr::SETRESGID | nr::SETGROUPS => Ok(0),
        nr::SETPRIORITY | nr::PRCTL | nr::SETRLIMIT | nr::MEMBARRIER | nr::SET_ROBUST_LIST => Ok(0),
        nr::FUTEX => crate::futex::sys_futex(a0, a1, a2, a3, a4, a5),
        nr::RSEQ | nr::MREMAP | nr::WAITID | nr::GETDENTS => Err(ENOSYS),
        nr::GETPRIORITY => Ok(20), // nice 0
        nr::GETRESUID | nr::GETRESGID => { write_user(a0, 0u32)?; write_user(a1, 0u32)?; write_user(a2, 0u32)?; Ok(0) }
        nr::GETGROUPS => Ok(0),
        nr::UMASK => Ok(process::with_current(|p| core::mem::replace(&mut p.umask, a0 as u32 & 0o777)) as u64),
        nr::SETSID => process::with_current(|p| { p.pgid = p.pid; Ok(p.pid) }),
        nr::GETSID => Ok(process::INIT_PID.load(Ordering::Relaxed)),
        nr::GETRLIMIT => sys_prlimit(0, a0, 0, a1),
        nr::PRLIMIT64 => sys_prlimit(a0, a1, a2, a3),
        nr::GETRUSAGE => sys_getrusage(a0, a1),
        nr::TIMES => sys_times(a0),
        nr::SYSINFO => sys_sysinfo(a0),
        nr::SYSLOG => sys_syslog(a0, a1, a2),
        nr::GETTIMEOFDAY => {
            if a0 != 0 { let ns = crate::time::realtime_ns(); write_user(a0, [ns / 1_000_000_000, ns % 1_000_000_000 / 1000])?; }
            Ok(0)
        }
        nr::TIME => { let t = crate::time::unix_seconds(); if a0 != 0 { write_user(a0, t)?; } Ok(t) }
        nr::CLOCK_GETRES => { if a1 != 0 { write_user(a1, [0u64, 1])?; } Ok(0) }
        nr::CLOCK_NANOSLEEP => sys_clock_nanosleep(a0, a1, a2),
        nr::STATFS => path_arg(AT_FDCWD, a0).and_then(|(c, p)| sys_statfs(&c, &p, a1)),
        nr::FSTATFS => get_file(a0).and_then(|f| { let path = f.lock().path.clone(); sys_statfs("/", &path, a1) }),
        nr::SCHED_GETAFFINITY => { if a1 < 8 { return_err(EINVAL) } else { write_user(a2, 1u64)?; Ok(8) } }
        nr::GETCPU => { if a0 != 0 { write_user(a0, 0u32)?; } if a1 != 0 { write_user(a1, 0u32)?; } Ok(0) }
        nr::SENDMSG => sys_sendmsg(a0, a1),
        nr::RECVMSG => sys_recvmsg(a0, a1, a2),
        nr::SENDFILE => sys_sendfile(a0, a1, a2, a3),
        nr::PIPE => sys_pipe2(a0, 0),
        nr::PIPE2 => sys_pipe2(a0, a1),
        nr::SOCKET => sys_socket(a0, a1, a2),
        nr::CONNECT => sys_connect(a0, a1, a2),
        nr::SENDTO => sys_sendto(a0, a1, a2, a4, a5),
        nr::RECVFROM => sys_recvfrom(a0, a1, a2, a3, a4, a5),
        nr::BIND => sys_bind(a0, a1, a2),
        nr::LISTEN => socket_of(a0).and_then(|id| crate::net::listen(id, a1 as usize)).map(|_| 0),
        nr::ACCEPT => sys_accept4(a0, a1, a2, 0),
        nr::ACCEPT4 => sys_accept4(a0, a1, a2, a3),
        nr::SETSOCKOPT => sys_setsockopt(a0, a1, a2, a3, a4),
        nr::GETSOCKNAME => sys_getsockname(a0, a1, a2, false),
        nr::GETPEERNAME => sys_getsockname(a0, a1, a2, true),
        nr::SHUTDOWN => socket_of(a0).map(|_| 0),
        nr::READ => sys_read(a0, a1, a2),
        nr::WRITE => sys_write(a0, a1, a2),
        nr::WRITEV => sys_writev(a0, a1, a2),
        nr::OPEN => sys_openat(AT_FDCWD, a0, a1, a2),
        nr::OPENAT => sys_openat(a0 as i64, a1, a2, a3),
        nr::CLOSE => sys_close(a0),
        nr::STAT | nr::LSTAT => sys_stat(a0, a1),
        nr::FSTAT => sys_fstat(a0, a1),
        nr::NEWFSTATAT => sys_newfstatat(a0 as i64, a1, a2, a3),
        nr::LSEEK => sys_lseek(a0, a1 as i64, a2),
        nr::GETDENTS64 => sys_getdents64(a0, a1, a2),
        nr::ACCESS => sys_access(a0),
        nr::DUP => dup_into(a0, None, false),
        nr::DUP2 => if a0 == a1 { get_file(a0).map(|_| a1) } else { dup_into(a0, Some(a1), false) },
        nr::DUP3 => if a0 == a1 { Err(EINVAL) } else { dup_into(a0, Some(a1), a2 as u32 & O_CLOEXEC != 0) },
        nr::FCNTL => sys_fcntl(a0, a1, a2),
        nr::GETCWD => sys_getcwd(a0, a1),
        nr::CHDIR => sys_chdir(a0),
        nr::MKDIR => sys_mkdirat(AT_FDCWD, a0),
        nr::MKDIRAT => sys_mkdirat(a0 as i64, a1),
        nr::RMDIR => path_arg(AT_FDCWD, a0).and_then(|(c, p)| fs::unlink(&c, &p, true)).map(|_| 0),
        nr::UNLINK => path_arg(AT_FDCWD, a0).and_then(|(c, p)| fs::unlink(&c, &p, false)).map(|_| 0),
        nr::UNLINKAT => path_arg(a0 as i64, a1).and_then(|(c, p)| fs::unlink(&c, &p, a2 & 0x200 != 0)).map(|_| 0),
        nr::MMAP => sys_mmap(a0, a1, a2, a3, a4 as i64, a5),
        nr::MUNMAP => sys_munmap(a0, a1),
        nr::MPROTECT => Ok(0), // accepted but not enforced yet
        nr::BRK => sys_brk(a0),
        nr::RT_SIGACTION => signal::sys_rt_sigaction(a0, a1, a2, a3),
        nr::RT_SIGPROCMASK => signal::sys_rt_sigprocmask(a0, a1, a2, a3),
        nr::RT_SIGRETURN => signal::sigreturn(f),
        nr::RT_SIGPENDING => signal::sys_rt_sigpending(a0, a1),
        nr::RT_SIGSUSPEND => if a1 != 8 { Err(EINVAL) } else { read_user::<u64>(a0).and_then(|m| signal::sys_sigsuspend(Some(m))) },
        nr::PAUSE => signal::sys_sigsuspend(None),
        nr::SIGALTSTACK => if a1 != 0 { write_user(a1, [0u64, 2, 0]).map(|_| 0) } else { Ok(0) }, // no alternate stacks
        nr::ALARM => Ok(signal::set_alarm(a0.saturating_mul(1_000_000), 0).0.div_ceil(1_000_000)),
        nr::SETITIMER => sys_setitimer(a0, a1, a2),
        nr::GETITIMER => sys_getitimer(a0, a1),
        nr::TKILL => sys_kill(a0 as i64, a1),
        nr::TGKILL => sys_kill(a1 as i64, a2),
        nr::IOCTL => sys_ioctl(a0, a1, a2),
        nr::SCHED_YIELD => { process::schedule(); Ok(0) }
        nr::NANOSLEEP => sys_nanosleep(a0),
        nr::GETPID | nr::GETTID | nr::SET_TID_ADDRESS => Ok(process::current_pid()),
        nr::GETPPID => Ok(process::with_current(|p| p.ppid)),
        nr::GETPGRP => Ok(process::with_current(|p| p.pgid)),
        nr::GETPGID => sys_getpgid(a0),
        nr::SETPGID => sys_setpgid(a0, a1),
        nr::GETUID | nr::GETGID | nr::GETEUID | nr::GETEGID => Ok(0), // everyone is root
        nr::FORK | nr::VFORK => process::fork(f),
        nr::CLONE => {
            // Only the fork-like form (exit signal in the low byte, no CLONE_* flags).
            if a0 & !0xff != 0 {
                serial_println!("[syscall] clone flags {:#x} unsupported (no threads yet)", a0);
                Err(ENOSYS)
            } else {
                process::fork(f)
            }
        }
        nr::EXECVE => sys_execve(f, a0, a1, a2),
        nr::WAIT4 => sys_wait4(a0 as i64, a1, a2, a3),
        nr::KILL => sys_kill(a0 as i64, a1),
        nr::UNAME => sys_uname(a0),
        nr::ARCH_PRCTL => sys_arch_prctl(a0, a1),
        nr::CLOCK_GETTIME => sys_clock_gettime(a0, a1),
        nr::GETRANDOM => sys_getrandom(a0, a1),
        nr::EXIT | nr::EXIT_GROUP => process::exit_current(process::exited(a0)),
        other => {
            // Log each unknown number once (programs often retry or probe).
            static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
            let (w, b) = ((other / 64) as usize % 8, 1u64 << (other % 64));
            if SEEN[w].fetch_or(b, Ordering::Relaxed) & b == 0 {
                serial_println!("[syscall] unimplemented syscall {} (pid {})", other, process::current_pid());
            }
            Err(ENOSYS)
        }
    }?) })();
    let ret = match r {
        Ok(v) => v,
        Err(e) => (-e) as u64,
    };
    // A safe point (no locks held): bottom halves raised during the call run now.
    if crate::sync::percpu::softirq_pending_fast() { crate::softirq::run_pending(false); }
    signal::deliver(f, ret)
}

// ---------------- user memory access ----------------

/// Check that `[ptr, ptr+len)` is user memory, mapped, and (if `write`) writable.
pub fn check_user(ptr: u64, len: u64, write: bool) -> Result<(), i64> {
    if len == 0 { return Ok(()); }
    let end = ptr.checked_add(len).ok_or(EFAULT)?;
    if ptr < USER_START || end > USER_END { return Err(EFAULT); }
    memory::with(|m| {
        let l4 = Cr3::read().0;
        let mut page = ptr & !0xFFF;
        while page < end {
            let mapper = unsafe { memory::mapper_for(l4, m.phys_offset) };
            match mapper.translate(VirtAddr::new(page)) {
                TranslateResult::Mapped { flags, .. }
                    if flags.contains(F::USER_ACCESSIBLE) && (!write || flags.contains(F::WRITABLE)) => {}
                // The kernel is about to write into a copy-on-write page: copy it now.
                TranslateResult::Mapped { flags, .. }
                    if write && flags.contains(process::COW) && process::resolve_cow(m, l4, page) => {}
                _ => return Err(EFAULT),
            }
            page += 4096;
        }
        Ok(())
    })
}

/// Physical address behind a mapped user address of the current process.
pub fn user_phys(ptr: u64) -> Result<u64, i64> {
    check_user(ptr, 1, false)?;
    memory::with(|m| {
        let mapper = unsafe { memory::mapper_for(Cr3::read().0, m.phys_offset) };
        match mapper.translate(VirtAddr::new(ptr)) {
            TranslateResult::Mapped { frame, offset, .. } => Ok(frame.start_address().as_u64() + offset),
            _ => Err(EFAULT),
        }
    })
}

fn user_slice<'a>(ptr: u64, len: u64) -> Result<&'a [u8], i64> {
    if len == 0 { return Ok(&[]); } // the pointer may be anything (even null) when empty
    check_user(ptr, len, false)?;
    Ok(unsafe { core::slice::from_raw_parts(ptr as *const u8, len as usize) })
}

fn user_slice_mut<'a>(ptr: u64, len: u64) -> Result<&'a mut [u8], i64> {
    if len == 0 { return Ok(&mut []); }
    check_user(ptr, len, true)?;
    Ok(unsafe { core::slice::from_raw_parts_mut(ptr as *mut u8, len as usize) })
}

pub fn write_user<T: Copy>(ptr: u64, value: T) -> Result<(), i64> {
    check_user(ptr, core::mem::size_of::<T>() as u64, true)?;
    unsafe { (ptr as *mut T).write_unaligned(value) };
    Ok(())
}

pub fn read_user<T: Copy>(ptr: u64) -> Result<T, i64> {
    check_user(ptr, core::mem::size_of::<T>() as u64, false)?;
    Ok(unsafe { (ptr as *const T).read_unaligned() })
}

/// Copy a NUL-terminated string out of user memory.
fn read_cstr(ptr: u64, max: usize) -> Result<String, i64> {
    let mut out = Vec::new();
    let mut p = ptr;
    loop {
        let page_end = (p & !0xFFF) + 0x1000;
        let chunk = user_slice(p, page_end - p)?;
        if let Some(i) = chunk.iter().position(|&b| b == 0) {
            out.extend_from_slice(&chunk[..i]);
            break;
        }
        out.extend_from_slice(chunk);
        if out.len() > max { return Err(ENAMETOOLONG); }
        p = page_end;
    }
    if out.len() > max { return Err(ENAMETOOLONG); }
    String::from_utf8(out).map_err(|_| EINVAL)
}

/// Copy a NULL-terminated array of string pointers (argv/envp).
fn read_str_array(ptr: u64) -> Result<Vec<String>, i64> {
    let mut v = Vec::new();
    if ptr == 0 { return Ok(v); }
    loop {
        let p: u64 = read_user(ptr + 8 * v.len() as u64)?;
        if p == 0 { return Ok(v); }
        if v.len() >= 256 { return Err(E2BIG); }
        v.push(read_cstr(p, 4096)?);
    }
}

// ---------------- file descriptors ----------------

const AT_FDCWD: i64 = -100;
const MAX_FDS: usize = 64;

fn get_file(fd: u64) -> Result<fs::FileRef, i64> {
    process::with_current(|p| {
        p.fds.get(fd as usize).and_then(|f| f.as_ref()).map(|f| f.file.clone()).ok_or(EBADF)
    })
}

/// Put `file` in the lowest free slot >= `min`.
fn install_fd(file: fs::FileRef, cloexec: bool, min: usize) -> SysResult {
    process::with_current(|p| {
        let i = (min..MAX_FDS).find(|&i| i >= p.fds.len() || p.fds[i].is_none()).ok_or(EMFILE)?;
        if i >= p.fds.len() { p.fds.resize_with(i + 1, || None); }
        p.fds[i] = Some(Fd { file, cloexec });
        Ok(i as u64)
    })
}

fn dup_into(old: u64, new: Option<u64>, cloexec: bool) -> SysResult {
    let file = get_file(old)?;
    match new {
        None => install_fd(file, cloexec, 0),
        Some(n) => {
            if n as usize >= MAX_FDS { return Err(EBADF); }
            let old = process::with_current(|p| {
                if p.fds.len() <= n as usize { p.fds.resize_with(n as usize + 1, || None); }
                p.fds[n as usize].replace(Fd { file, cloexec })
            });
            drop(old); // outside the scheduler lock
            Ok(n)
        }
    }
}

fn cwd() -> String { process::with_current(|p| p.cwd.clone()) }

/// Resolve a (dirfd, path) pair. Only AT_FDCWD or absolute paths are supported.
/// A path argument, with the directory it's relative to (cwd, or a directory fd's path).
fn path_arg(dirfd: i64, ptr: u64) -> Result<(String, String), i64> {
    let path = read_cstr(ptr, 4096)?;
    if dirfd == AT_FDCWD || path.starts_with('/') { return Ok((cwd(), path)); }
    let dir = get_file(dirfd as u64)?.lock().path.clone();
    if dir.is_empty() { return Err(ENOTDIR); }
    Ok((dir, path))
}

fn return_err(e: i64) -> SysResult { Err(e) }

fn sys_read(fd: u64, buf: u64, len: u64) -> SysResult {
    let file = get_file(fd)?;
    let out = user_slice_mut(buf, len)?;
    let (sock, pipe, nonblock) = { let f = file.lock(); (f.socket_id(), f.pipe_end(), f.flags & fs::O_NONBLOCK != 0) };
    if let Some(id) = sock { return sock_recv(id, out).map(|r| r.0 as u64); }
    if let Some((p, writer)) = pipe {
        if writer { return Err(EBADF); }
        return crate::pipe::read(&p, out, nonblock).map(|n| n as u64);
    }
    let is_tty = file.lock().is_tty();
    if is_tty { return tty::read(out, nonblock).map(|n| n as u64); }
    let r = file.lock().read(out).map(|n| n as u64);
    r
}

fn write_file(file: &fs::FileRef, data: &[u8]) -> SysResult {
    let (sock, pipe, nonblock) = { let f = file.lock(); (f.socket_id(), f.pipe_end(), f.flags & fs::O_NONBLOCK != 0) };
    if let Some(id) = sock { return sock_send(id, data, None); }
    if let Some((p, writer)) = pipe {
        if !writer { return Err(EBADF); }
        return crate::pipe::write(&p, data, nonblock).map(|n| n as u64);
    }
    let is_tty = file.lock().is_tty();
    if is_tty { tty::write(data); return Ok(data.len() as u64); }
    file.lock().write(data).map(|n| n as u64)
}

fn sys_write(fd: u64, buf: u64, len: u64) -> SysResult {
    let file = get_file(fd)?;
    write_file(&file, user_slice(buf, len)?)
}

fn sys_writev(fd: u64, iov: u64, iovcnt: u64) -> SysResult {
    let file = get_file(fd)?;
    if iovcnt > 1024 { return Err(EINVAL); }
    let mut total = 0;
    for i in 0..iovcnt {
        let base: u64 = read_user(iov + i * 16)?;
        let len: u64 = read_user(iov + i * 16 + 8)?;
        total += write_file(&file, user_slice(base, len)?)?;
    }
    Ok(total)
}

/// /dev/fd/N, /proc/self/fd/N, /dev/stdin|stdout|stderr: names for the caller's own
/// descriptors (bash's process substitution `<(cmd)` passes /dev/fd/63 to commands).
fn fd_alias(cwd: &str, path: &str) -> Option<u64> {
    let parts = fs::normalize(cwd, path);
    let p: Vec<&str> = parts.iter().map(|s| s.as_str()).collect();
    match p.as_slice() {
        ["dev", "stdin"] => Some(0),
        ["dev", "stdout"] => Some(1),
        ["dev", "stderr"] => Some(2),
        ["dev", "fd", n] | ["proc", "self", "fd", n] => n.parse().ok(),
        _ => None,
    }
}

fn sys_openat(dirfd: i64, path: u64, flags: u64, _mode: u64) -> SysResult {
    let (cwd, path) = path_arg(dirfd, path)?;
    if let Some(n) = fd_alias(&cwd, &path) {
        // Linux re-opens the same pipe/file; sharing the open file is the same for pipes
        // and close enough for files.
        return install_fd(get_file(n)?, flags as u32 & O_CLOEXEC != 0, 0);
    }
    let file = fs::open(&cwd, &path, flags as u32)?;
    install_fd(file, flags as u32 & O_CLOEXEC != 0, 0)
}

fn sys_close(fd: u64) -> SysResult {
    // The file is dropped (maybe closed) after the scheduler lock is released.
    let old = process::with_current(|p| match p.fds.get_mut(fd as usize) {
        Some(slot @ Some(_)) => Ok(slot.take()),
        _ => Err(EBADF),
    })?;
    drop(old);
    Ok(0)
}

fn sys_stat(path: u64, buf: u64) -> SysResult {
    let (cwd, path) = path_arg(AT_FDCWD, path)?;
    let st = match fd_alias(&cwd, &path) { Some(n) => get_file(n)?.lock().stat(), None => fs::stat_path(&cwd, &path)? };
    user_slice_mut(buf, 144)?.copy_from_slice(&st);
    Ok(0)
}

fn sys_fstat(fd: u64, buf: u64) -> SysResult {
    let st = get_file(fd)?.lock().stat();
    user_slice_mut(buf, 144)?.copy_from_slice(&st);
    Ok(0)
}

fn sys_newfstatat(dirfd: i64, path: u64, buf: u64, flags: u64) -> SysResult {
    const AT_EMPTY_PATH: u64 = 0x1000;
    if flags & AT_EMPTY_PATH != 0 && read_cstr(path, 4096)?.is_empty() {
        return sys_fstat(dirfd as u64, buf);
    }
    let (cwd, path) = path_arg(dirfd, path)?;
    let st = match fd_alias(&cwd, &path) { Some(n) => get_file(n)?.lock().stat(), None => fs::stat_path(&cwd, &path)? };
    user_slice_mut(buf, 144)?.copy_from_slice(&st);
    Ok(0)
}

fn sys_lseek(fd: u64, off: i64, whence: u64) -> SysResult {
    get_file(fd)?.lock().seek(off, whence)
}

fn sys_getdents64(fd: u64, buf: u64, len: u64) -> SysResult {
    let file = get_file(fd)?;
    let out = user_slice_mut(buf, len)?;
    let r = file.lock().getdents(out).map(|n| n as u64);
    r
}

fn sys_access(path: u64) -> SysResult {
    let (cwd, path) = path_arg(AT_FDCWD, path)?;
    fs::exists(&cwd, &path).map(|_| 0)
}

fn sys_fcntl(fd: u64, cmd: u64, arg: u64) -> SysResult {
    const F_DUPFD: u64 = 0; const F_GETFD: u64 = 1; const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3; const F_SETFL: u64 = 4; const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_GETLK: u64 = 5; const F_SETLK: u64 = 6; const F_SETLKW: u64 = 7;
    const F_OFD_GETLK: u64 = 36; const F_OFD_SETLK: u64 = 37; const F_OFD_SETLKW: u64 = 38;
    let file = get_file(fd)?;
    match cmd {
        F_DUPFD => install_fd(file, false, arg as usize),
        F_DUPFD_CLOEXEC => install_fd(file, true, arg as usize),
        F_GETFD => process::with_current(|p| Ok(p.fds[fd as usize].as_ref().unwrap().cloexec as u64)),
        F_SETFD => process::with_current(|p| { p.fds[fd as usize].as_mut().unwrap().cloexec = arg & 1 != 0; Ok(0) }),
        F_GETFL => Ok(file.lock().flags as u64),
        F_SETFL => {
            let mut f = file.lock();
            let keep = fs::O_NONBLOCK | fs::O_APPEND;
            f.flags = (f.flags & !keep) | (arg as u32 & keep);
            Ok(0)
        }
        // Advisory record locks (SQLite, dbm...): not enforced. F_GETLK always reports
        // "unlocked" (l_type = F_UNLCK), set/wait always succeed.
        F_GETLK | F_OFD_GETLK => { write_user(arg, 2u16)?; Ok(0) }
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => Ok(0),
        _ => Err(EINVAL),
    }
}

fn sys_getcwd(buf: u64, size: u64) -> SysResult {
    let c = cwd();
    if (c.len() + 1) as u64 > size { return Err(ERANGE); }
    let out = user_slice_mut(buf, c.len() as u64 + 1)?;
    out[..c.len()].copy_from_slice(c.as_bytes());
    out[c.len()] = 0;
    Ok(c.len() as u64 + 1)
}

fn sys_chdir(path: u64) -> SysResult {
    let (cwd, path) = path_arg(AT_FDCWD, path)?;
    if !fs::is_dir(&cwd, &path)? { return Err(ENOTDIR); }
    let new = fs::to_path(&fs::normalize(&cwd, &path));
    process::with_current(|p| p.cwd = new);
    Ok(0)
}

fn sys_mkdirat(dirfd: i64, path: u64) -> SysResult {
    let (cwd, path) = path_arg(dirfd, path)?;
    fs::mkdir(&cwd, &path).map(|_| 0)
}

// ---------------- processes ----------------

fn sys_execve(f: &mut SyscallFrame, path: u64, argv: u64, envp: u64) -> SysResult {
    let path = read_cstr(path, 4096)?;
    let argv = read_str_array(argv)?;
    let envp = read_str_array(envp)?;
    process::execve(f, &path, argv, envp).map(|_| 0)
}

fn sys_wait4(pid: i64, wstatus: u64, options: u64, rusage: u64) -> SysResult {
    let (child, st, ticks) = process::wait_child(pid, options)?;
    if child != 0 && wstatus != 0 { write_user(wstatus, st)?; }
    if child != 0 && rusage != 0 {
        // struct rusage: ru_utime, ru_stime, then 14 longs (we only track CPU time)
        let mut v = [0u64; 18];
        v[0..2].copy_from_slice(&ticks_to_tv(ticks));
        write_user(rusage, v)?;
    }
    Ok(child)
}

fn sys_kill(pid: i64, sig: u64) -> SysResult {
    if sig > 63 { return Err(EINVAL); }
    let sig = sig as u8;
    let my_pgid = process::with_current(|p| p.pgid);
    let (matched, _) = match pid {
        p if p > 0 => process::signal_where(sig, |x| x.pid == p as u64),
        0 => process::signal_where(sig, |x| x.pgid == my_pgid),
        -1 => process::signal_where(sig, |x| x.pid != process::INIT_PID.load(Ordering::Relaxed)),
        p => process::signal_where(sig, |x| x.pgid == (-p) as u64),
    };
    if matched == 0 { Err(ESRCH) } else { Ok(0) }
}

fn sys_getpgid(pid: u64) -> SysResult {
    process::with_sched(|s| {
        let pid = if pid == 0 { process::current_pid() } else { pid };
        s.procs.get(&pid).filter(|p| p.pid != 0).map(|p| p.pgid).ok_or(ESRCH)
    })
}

fn sys_setpgid(pid: u64, pgid: u64) -> SysResult {
    process::with_sched(|s| {
        let me = process::current_pid();
        let pid = if pid == 0 { me } else { pid };
        let pgid = if pgid == 0 { pid } else { pgid };
        let p = s.procs.get_mut(&pid).ok_or(ESRCH)?;
        if p.pid != me && p.ppid != me { return Err(ESRCH); }
        p.pgid = pgid;
        Ok(0)
    })
}

// ---------------- tty ioctl ----------------

const TCGETS: u64 = 0x5401;
const TCSETS: u64 = 0x5402;
const TCSETSW: u64 = 0x5403;
const TCSETSF: u64 = 0x5404;
const TCSBRK: u64 = 0x5409;
const TCXONC: u64 = 0x540A;
const TCFLSH: u64 = 0x540B;
const TIOCSCTTY: u64 = 0x540E;
const TIOCSWINSZ: u64 = 0x5414;
const FIONREAD: u64 = 0x541B;
const TIOCNOTTY: u64 = 0x5422;
const TIOCGSID: u64 = 0x5429;
const TIOCGPGRP: u64 = 0x540F;
const TIOCSPGRP: u64 = 0x5410;
const TIOCGWINSZ: u64 = 0x5413;

fn sys_ioctl(fd: u64, req: u64, arg: u64) -> SysResult {
    if !get_file(fd)?.lock().is_tty() { return Err(ENOTTY); }
    match req {
        TIOCGWINSZ => { let (w, h) = crate::vga::size(); write_user(arg, [h as u16 - 1, w as u16, 0u16, 0u16])?; Ok(0) }
        TCGETS => { write_user(arg, tty::termios())?; Ok(0) }
        TCSETS | TCSETSW | TCSETSF => { let t: tty::Termios = read_user(arg)?; tty::set_termios(t, req == TCSETSF); Ok(0) }
        TCFLSH => { if arg != 1 { tty::set_termios(tty::termios(), true); } Ok(0) }
        FIONREAD => { write_user(arg, tty::available() as u32)?; Ok(0) }
        TIOCSWINSZ | TIOCSCTTY | TIOCNOTTY | TCXONC | TCSBRK => Ok(0),
        TIOCGSID => { write_user(arg, process::INIT_PID.load(Ordering::Relaxed) as u32)?; Ok(0) }
        TIOCGPGRP => { write_user(arg, tty::foreground() as u32)?; Ok(0) }
        TIOCSPGRP => { let pg: u32 = read_user(arg)?; tty::set_foreground(pg as u64); Ok(0) }
        _ => Err(ENOTTY),
    }
}

// ---------------- memory ----------------

fn sys_brk(addr: u64) -> SysResult {
    process::with_current(|p| {
        let sp = p.space.as_mut().ok_or(EINVAL)?;
        // Linux semantics: on failure (or a query with 0) return the current break.
        if addr == 0 || addr < sp.brk_start || addr >= sp.mmap_next.min(USER_END) { return Ok(sp.brk); }
        let old_top = (sp.brk + 0xFFF) & !0xFFF;
        let new_top = (addr + 0xFFF) & !0xFFF;
        let l4 = sp.l4;
        let ok = memory::with(|m| {
            if new_top > old_top {
                process::map_user_range(m, l4, old_top, new_top,
                    F::PRESENT | F::WRITABLE | F::USER_ACCESSIBLE | F::NO_EXECUTE).is_ok()
            } else {
                if new_top < old_top { process::unmap_user_range(m, l4, new_top, old_top); }
                true
            }
        });
        if ok { sp.brk = addr; }
        Ok(sp.brk)
    })
}

const PROT_WRITE: u64 = 2;
const PROT_EXEC: u64 = 4;
const MAP_PRIVATE: u64 = 0x02;
const MAP_FIXED: u64 = 0x10;
const MAP_ANONYMOUS: u64 = 0x20;

fn sys_mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: i64, _off: u64) -> SysResult {
    if len == 0 { return Err(EINVAL); }
    if flags & MAP_ANONYMOUS == 0 || fd != -1 {
        serial_println!("[syscall] mmap: only MAP_ANONYMOUS is supported");
        return Err(ENOSYS);
    }
    if flags & MAP_PRIVATE == 0 { return Err(EINVAL); }
    let len = (len + 0xFFF) & !0xFFF;
    process::with_current(|p| {
        let sp = p.space.as_mut().ok_or(EINVAL)?;
        let start = if flags & MAP_FIXED != 0 {
            if addr & 0xFFF != 0 { return Err(EINVAL); }
            addr
        } else {
            let s = sp.mmap_next;
            sp.mmap_next += len;
            s
        };
        let end = start.checked_add(len).ok_or(ENOMEM)?;
        if start < USER_START || end > process::STACK_TOP - process::STACK_SIZE { return Err(ENOMEM); }
        let mut fl = F::PRESENT | F::USER_ACCESSIBLE;
        if prot & PROT_WRITE != 0 { fl |= F::WRITABLE; }
        if prot & PROT_EXEC == 0 { fl |= F::NO_EXECUTE; }
        let l4 = sp.l4;
        memory::with(|m| process::map_user_range(m, l4, start, end, fl)).map_err(|_| ENOMEM)?;
        Ok(start)
    })
}

fn sys_munmap(addr: u64, len: u64) -> SysResult {
    if addr & 0xFFF != 0 || len == 0 { return Err(EINVAL); }
    let end = addr.checked_add((len + 0xFFF) & !0xFFF).ok_or(EINVAL)?;
    if addr < USER_START || end > USER_END { return Err(EINVAL); }
    let l4 = process::with_current(|p| p.space.as_ref().map(|s| s.l4)).ok_or(EINVAL)?;
    memory::with(|m| process::unmap_user_range(m, l4, addr, end));
    Ok(0)
}

// ---------------- misc ----------------

fn sys_uname(buf: u64) -> SysResult {
    let out = user_slice_mut(buf, 65 * 6)?;
    out.fill(0);
    let fields: [&[u8]; 6] = [b"rust-os", b"rust-os", b"0.2.0", b"#1 rust-os", b"x86_64", b"(none)"];
    for (i, f) in fields.iter().enumerate() { out[i * 65..i * 65 + f.len()].copy_from_slice(f); }
    Ok(0)
}

fn sys_arch_prctl(code: u64, addr: u64) -> SysResult {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    match code {
        ARCH_SET_FS => {
            if !(USER_START..USER_END).contains(&addr) { return Err(EFAULT); }
            FsBase::write(VirtAddr::new(addr));
            Ok(0)
        }
        ARCH_GET_FS => { write_user(addr, FsBase::read().as_u64())?; Ok(0) }
        _ => Err(EINVAL),
    }
}

fn sys_clock_gettime(clock: u64, ts: u64) -> SysResult {
    const CLOCK_REALTIME: u64 = 0;
    const CLOCK_REALTIME_COARSE: u64 = 5;
    if clock > 11 { return Err(EINVAL); }
    let ns = match clock {
        CLOCK_REALTIME | CLOCK_REALTIME_COARSE => crate::time::realtime_ns(),
        _ => crate::time::monotonic_ns(),
    };
    write_user(ts, [ns / 1_000_000_000, ns % 1_000_000_000])?;
    Ok(0)
}

fn sys_nanosleep(req: u64) -> SysResult {
    let [sec, nsec]: [u64; 2] = read_user(req)?;
    if nsec >= 1_000_000_000 { return Err(EINVAL); }
    let ns = sec.saturating_mul(1_000_000_000).saturating_add(nsec);
    process::sleep_until_ns(crate::time::monotonic_ns().saturating_add(ns)).map(|_| 0)
}

static RNG_STATE: AtomicU64 = AtomicU64::new(0);

/// xorshift64* seeded from the timestamp counter. Not cryptographic.
pub fn rand_u64() -> u64 {
    let mut x = RNG_STATE.load(Ordering::Relaxed);
    if x == 0 { x = unsafe { core::arch::x86_64::_rdtsc() } | 1; }
    x ^= x >> 12; x ^= x << 25; x ^= x >> 27;
    RNG_STATE.store(x, Ordering::Relaxed);
    x.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn sys_getrandom(buf: u64, len: u64) -> SysResult {
    let out = user_slice_mut(buf, len.min(1 << 20))?;
    for chunk in out.chunks_mut(8) {
        let r = rand_u64().to_le_bytes();
        chunk.copy_from_slice(&r[..chunk.len()]);
    }
    Ok(out.len() as u64)
}

// ---------------- sockets ----------------

const AF_INET: u64 = 2;

fn socket_of(fd: u64) -> Result<u32, i64> {
    let file = get_file(fd)?;
    let id = file.lock().socket_id();
    id.ok_or(ENOTSOCK)
}

/// Block until `f` produces a value, the socket's receive timeout passes (EAGAIN), or a
/// signal with a handler arrives (restarted under SA_RESTART unless there is a timeout,
/// like Linux). Sleeps on the network wait queue, running the stack before each check.
fn net_wait<T>(id: u32, mut f: impl FnMut() -> Result<Option<T>, i64>) -> Result<T, i64> {
    let ms = crate::net::rcvtimeo(id);
    let deadline = (ms != 0).then(|| crate::time::monotonic_ns() + ms * 1_000_000);
    let intr = if ms == 0 { ERESTARTSYS } else { EINTR };
    let mut out = None;
    let done = process::wait_interruptible(&[&crate::net::NET_WQ], deadline, intr, || {
        crate::net::poll();
        match f() {
            Ok(None) => false,
            r => { out = Some(r); true }
        }
    })?;
    match out {
        Some(r) if done => r.map(|v| v.unwrap()),
        _ => Err(EAGAIN),
    }
}

fn read_sockaddr(addr: u64, len: u64) -> Result<(crate::net::Ip, u16), i64> {
    if len < 16 { return Err(EINVAL); }
    let b: [u8; 16] = read_user(addr)?;
    if u16::from_le_bytes([b[0], b[1]]) as u64 != AF_INET { return Err(EAFNOSUPPORT); }
    Ok(([b[4], b[5], b[6], b[7]], u16::from_be_bytes([b[2], b[3]])))
}

fn write_sockaddr(addr: u64, lenp: u64, ip: crate::net::Ip, port: u16) -> Result<(), i64> {
    if addr == 0 { return Ok(()); }
    let mut b = [0u8; 16];
    b[0..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    b[2..4].copy_from_slice(&port.to_be_bytes());
    b[4..8].copy_from_slice(&ip);
    let avail: u32 = if lenp != 0 { read_user(lenp)? } else { 16 };
    let n = (avail as usize).min(16);
    user_slice_mut(addr, n as u64)?.copy_from_slice(&b[..n]);
    if lenp != 0 { write_user(lenp, 16u32)?; }
    Ok(())
}

fn sys_socket(domain: u64, ty: u64, proto: u64) -> SysResult {
    const SOCK_CLOEXEC: u64 = 0o2000000;
    const SOCK_NONBLOCK: u64 = 0o4000;
    if domain != AF_INET { return Err(EAFNOSUPPORT); }
    let id = crate::net::socket((ty & !(SOCK_CLOEXEC | SOCK_NONBLOCK)) as u32, proto as u32)?;
    install_fd(fs::OpenFile::socket(id), ty & SOCK_CLOEXEC != 0, 0)
}

fn sys_connect(fd: u64, addr: u64, len: u64) -> SysResult {
    let id = socket_of(fd)?;
    let (ip, port) = read_sockaddr(addr, len)?;
    crate::net::connect(id, ip, port)?;
    // TCP: wait for the handshake (timeouts come from the retransmission limit).
    let mut f = || crate::net::connect_result(id);
    let ms = crate::net::rcvtimeo(id);
    crate::net::set_rcvtimeo(id, 0)?;
    let r = net_wait(id, &mut f);
    crate::net::set_rcvtimeo(id, ms)?;
    r.map(|_| 0).map_err(|e| if e == ERESTARTSYS { EINTR } else { e })
}

fn sock_send(id: u32, data: &[u8], to: Option<(crate::net::Ip, u16)>) -> SysResult {
    let mut sent = 0;
    while sent < data.len() || data.is_empty() {
        let n = match net_wait(id, || crate::net::send(id, &data[sent..], to)) {
            Ok(n) => n,
            Err(_) if sent > 0 => break, // interrupted after a partial send: report it
            Err(e) => return Err(e),
        };
        sent += n;
        if data.is_empty() { break; }
    }
    Ok(sent as u64)
}

fn sock_recv(id: u32, out: &mut [u8]) -> Result<(usize, crate::net::Ip, u16), i64> {
    net_wait(id, || crate::net::recv(id, out))
}

fn sys_sendto(fd: u64, buf: u64, len: u64, addr: u64, alen: u64) -> SysResult {
    let id = socket_of(fd)?;
    let to = if addr != 0 { Some(read_sockaddr(addr, alen)?) } else { None };
    sock_send(id, user_slice(buf, len)?, to)
}

fn sys_recvfrom(fd: u64, buf: u64, len: u64, flags: u64, addr: u64, alen: u64) -> SysResult {
    const MSG_DONTWAIT: u64 = 0x40;
    let id = socket_of(fd)?;
    let out = user_slice_mut(buf, len)?;
    let (n, ip, port) = if flags & MSG_DONTWAIT != 0 {
        crate::net::poll();
        crate::net::recv(id, out)?.ok_or(EAGAIN)?
    } else {
        sock_recv(id, out)?
    };
    write_sockaddr(addr, alen, ip, port)?;
    Ok(n as u64)
}

fn sys_accept4(fd: u64, addr: u64, lenp: u64, flags: u64) -> SysResult {
    const SOCK_CLOEXEC: u64 = 0o2000000;
    const SOCK_NONBLOCK: u64 = 0o4000;
    if flags & !(SOCK_CLOEXEC | SOCK_NONBLOCK) != 0 { return Err(EINVAL); }
    let id = socket_of(fd)?;
    let (cid, ip, port) = net_wait(id, || crate::net::accept(id))?;
    let file = fs::OpenFile::socket(cid); // dropping it on error closes the connection
    write_sockaddr(addr, lenp, ip, port)?;
    install_fd(file, flags & SOCK_CLOEXEC != 0, 0)
}

fn sys_bind(fd: u64, addr: u64, len: u64) -> SysResult {
    let id = socket_of(fd)?;
    let (_, port) = read_sockaddr(addr, len)?;
    crate::net::bind(id, port).map(|_| 0)
}

fn sys_setsockopt(fd: u64, level: u64, opt: u64, val: u64, len: u64) -> SysResult {
    const SOL_SOCKET: u64 = 1;
    const SO_RCVTIMEO: u64 = 20;
    let id = socket_of(fd)?;
    if level == SOL_SOCKET && opt == SO_RCVTIMEO {
        if len < 16 { return Err(EINVAL); }
        let [sec, usec]: [u64; 2] = read_user(val)?;
        crate::net::set_rcvtimeo(id, sec.saturating_mul(1000) + usec / 1000)?;
    }
    Ok(0) // other options are accepted and ignored
}

fn sys_getsockname(fd: u64, addr: u64, lenp: u64, peer: bool) -> SysResult {
    let id = socket_of(fd)?;
    let (ip, port) = if peer {
        crate::net::peer(id).ok_or(ENOTCONN)?
    } else {
        (crate::net::local_ip(), crate::net::local_port(id))
    };
    write_sockaddr(addr, lenp, ip, port).map(|_| 0)
}

// ---------------- pipes ----------------

fn sys_pipe2(fds: u64, flags: u64) -> SysResult {
    if flags as u32 & !(fs::O_CLOEXEC | fs::O_NONBLOCK) != 0 { return Err(EINVAL); }
    check_user(fds, 8, true)?;
    let cloexec = flags as u32 & fs::O_CLOEXEC != 0;
    let (r, w) = fs::OpenFile::pipe(flags as u32);
    let rfd = install_fd(r, cloexec, 0)?;
    let wfd = match install_fd(w, cloexec, 0) {
        Ok(fd) => fd,
        Err(e) => { sys_close(rfd)?; return Err(e); }
    };
    write_user(fds, [rfd as u32, wfd as u32])?;
    Ok(0)
}

// ---------------- timers ----------------

fn sys_setitimer(which: u64, new: u64, old: u64) -> SysResult {
    if which != 0 { return Err(EINVAL); } // ITIMER_REAL only
    let [is, ius, vs, vus]: [u64; 4] = read_user(new)?;
    let (left, iv) = signal::set_alarm(vs * 1_000_000 + vus, is * 1_000_000 + ius);
    if old != 0 { write_user(old, [iv / 1_000_000, iv % 1_000_000, left / 1_000_000, left % 1_000_000])?; }
    Ok(0)
}

fn sys_getitimer(which: u64, cur: u64) -> SysResult {
    if which != 0 { return Err(EINVAL); }
    let (left, iv) = signal::get_alarm();
    write_user(cur, [iv / 1_000_000, iv % 1_000_000, left / 1_000_000, left % 1_000_000])?;
    Ok(0)
}

// ---------------- poll / select ----------------

const POLLIN: u16 = 1;
const POLLPRI: u16 = 2;
const POLLOUT: u16 = 4;
const POLLERR: u16 = 8;
const POLLHUP: u16 = 0x10;
const POLLNVAL: u16 = 0x20;

/// Readiness of one fd as poll revents for the `events` asked for.
fn fd_ready(fd: i32, events: u16) -> u16 {
    if fd < 0 { return 0; }
    let Ok(file) = get_file(fd as u64) else { return POLLNVAL };
    let (sock, pipe, tty) = { let f = file.lock(); (f.socket_id(), f.pipe_end(), f.is_tty()) };
    let (r, w, hup) = if let Some(id) = sock {
        crate::net::poll_state(id)
    } else if let Some((p, writer)) = pipe {
        crate::pipe::poll_state(&p, writer)
    } else if tty {
        (tty::available() > 0, true, false)
    } else {
        (true, true, false) // regular files are always ready
    };
    let mut rev = 0;
    if r && events & (POLLIN | POLLPRI) != 0 { rev |= POLLIN & events; }
    if w && events & POLLOUT != 0 { rev |= POLLOUT; }
    if hup { rev |= POLLHUP; }
    rev
}

/// The wait queues that announce readiness changes of a set of fds.
#[derive(Default)]
struct PollQueues { pipes: Vec<alloc::sync::Arc<crate::sync::WaitQueue>>, net: bool, tty: bool }

impl PollQueues {
    fn add(&mut self, fd: i32) {
        if fd < 0 { return; }
        let Ok(file) = get_file(fd as u64) else { return };
        let f = file.lock();
        if f.socket_id().is_some() { self.net = true; }
        else if let Some((p, _)) = f.pipe_end() { self.pipes.push(p.readq.clone()); self.pipes.push(p.writeq.clone()); }
        else if f.is_tty() { self.tty = true; }
    }
}

/// Wait until `ready()` reports something, the timeout (ms) passes, or a signal with a
/// handler arrives (EINTR; restarted only if no handler runs and there is no timeout).
fn poll_wait(timeout_ms: Option<u64>, qs: PollQueues, mut ready: impl FnMut() -> Result<u64, i64>) -> SysResult {
    let deadline = timeout_ms.map(|ms| crate::time::monotonic_ns() + ms * 1_000_000);
    let mut queues: Vec<&crate::sync::WaitQueue> = qs.pipes.iter().map(|q| &**q).collect();
    if qs.net { queues.push(&crate::net::NET_WQ); }
    if qs.tty { queues.push(&tty::TTY_WQ); }
    let intr = if timeout_ms.is_none() { ERESTARTNOHAND } else { EINTR };
    let mut result = Ok(0);
    process::wait_interruptible(&queues, deadline, intr, || {
        if qs.net { crate::net::poll(); }
        result = ready();
        !matches!(result, Ok(0))
    })?;
    result
}

fn sys_poll(fds: u64, nfds: u64, timeout_ms: Option<u64>) -> SysResult {
    if nfds > 1024 { return Err(EINVAL); }
    check_user(fds, nfds * 8, true)?;
    let mut qs = PollQueues::default();
    for i in 0..nfds {
        let fd: i32 = read_user(fds + i * 8)?;
        qs.add(fd);
    }
    poll_wait(timeout_ms, qs, || {
        let mut n = 0;
        for i in 0..nfds {
            let [fd, ev]: [u32; 2] = read_user(fds + i * 8)?;
            let rev = fd_ready(fd as i32, ev as u16);
            write_user(fds + i * 8 + 6, rev)?;
            if rev != 0 { n += 1; }
        }
        Ok(n)
    })
}

fn sys_select(nfds: u64, rset: u64, wset: u64, eset: u64, timeout_ms: Option<u64>) -> SysResult {
    if nfds > 1024 { return Err(EINVAL); }
    let words = nfds.div_ceil(64);
    let read_set = |p: u64| -> Result<Vec<u64>, i64> {
        if p == 0 { return Ok(alloc::vec![0; words as usize]); }
        (0..words).map(|i| read_user::<u64>(p + i * 8)).collect()
    };
    let (want_r, want_w) = (read_set(rset)?, read_set(wset)?);
    let (mut out_r, mut out_w) = (alloc::vec![0u64; words as usize], alloc::vec![0u64; words as usize]);
    let mut qs = PollQueues::default();
    for fd in 0..nfds {
        let (w, b) = ((fd / 64) as usize, 1u64 << (fd % 64));
        if (want_r[w] | want_w[w]) & b != 0 { qs.add(fd as i32); }
    }
    let n = poll_wait(timeout_ms, qs, || {
        let mut n = 0;
        for fd in 0..nfds {
            let (w, b) = ((fd / 64) as usize, 1u64 << (fd % 64));
            let (r_want, w_want) = (want_r[w] & b != 0, want_w[w] & b != 0);
            if !r_want && !w_want { continue; }
            let rev = fd_ready(fd as i32, POLLIN | POLLOUT);
            if rev & POLLNVAL != 0 { return Err(EBADF); }
            out_r[w] &= !b; out_w[w] &= !b;
            if r_want && rev & (POLLIN | POLLHUP | POLLERR) != 0 { out_r[w] |= b; n += 1; }
            if w_want && rev & (POLLOUT | POLLERR) != 0 { out_w[w] |= b; n += 1; }
        }
        Ok(n)
    })?;
    for i in 0..words {
        if rset != 0 { write_user(rset + i * 8, out_r[i as usize])?; }
        if wset != 0 { write_user(wset + i * 8, out_w[i as usize])?; }
        if eset != 0 { write_user(eset + i * 8, 0u64)?; }
    }
    Ok(n)
}

// ---------------- more files ----------------

fn sys_readv(fd: u64, iov: u64, iovcnt: u64) -> SysResult {
    if iovcnt > 1024 { return Err(EINVAL); }
    let mut total = 0;
    for i in 0..iovcnt {
        let base: u64 = read_user(iov + i * 16)?;
        let len: u64 = read_user(iov + i * 16 + 8)?;
        if len == 0 { continue; }
        let n = sys_read(fd, base, len)?;
        total += n;
        if n < len { break; }
    }
    Ok(total)
}

fn sys_pread(fd: u64, buf: u64, len: u64, off: u64, write: bool) -> SysResult {
    let file = get_file(fd)?;
    let mut f = file.lock();
    let saved = f.seek(0, 1)?; // pread/pwrite don't move the file offset
    f.seek(off as i64, 0)?;
    let r = if write { f.write(user_slice(buf, len)?) } else { f.read(user_slice_mut(buf, len)?) };
    f.seek(saved as i64, 0)?;
    r.map(|n| n as u64)
}

fn sys_fchdir(fd: u64) -> SysResult {
    let path = get_file(fd)?.lock().path.clone();
    if path.is_empty() || !fs::is_dir("/", &path)? { return Err(ENOTDIR); }
    process::with_current(|p| p.cwd = path);
    Ok(0)
}

fn sys_renameat(odir: i64, old: u64, ndir: i64, new: u64) -> SysResult {
    let (oc, op) = path_arg(odir, old)?;
    let (nc, np) = path_arg(ndir, new)?;
    // Make both absolute so one cwd works for both.
    let oabs = fs::to_path(&fs::normalize(&oc, &op));
    let nabs = fs::to_path(&fs::normalize(&nc, &np));
    fs::rename("/", &oabs, &nabs).map(|_| 0)
}

fn sys_readlinkat(dirfd: i64, path: u64, buf: u64, size: u64) -> SysResult {
    let (c, p) = path_arg(dirfd, path)?;
    let target = fs::readlink(&c, &p)?;
    let n = target.len().min(size as usize);
    user_slice_mut(buf, n as u64)?.copy_from_slice(&target.as_bytes()[..n]);
    Ok(n as u64)
}

fn sys_statfs(cwd: &str, path: &str, buf: u64) -> SysResult {
    let (ty, bsize, blocks, bfree, files, ffree) = fs::statfs(cwd, path)?;
    let mut v = [0u64; 15];
    v[0] = ty; v[1] = bsize; v[2] = blocks; v[3] = bfree; v[4] = bfree; v[5] = files; v[6] = ffree;
    v[8] = 255; v[9] = bsize; // f_namelen, f_frsize
    write_user(buf, v)?;
    Ok(0)
}

fn sys_prlimit(pid: u64, resource: u64, new: u64, old: u64) -> SysResult {
    if pid != 0 && pid != process::current_pid() { return Err(ESRCH); }
    let _ = new; // limits aren't enforced
    if old != 0 {
        const INF: u64 = u64::MAX;
        let v = match resource {
            3 => [8 << 20, INF], // RLIMIT_STACK
            7 => [1024, 1024],   // RLIMIT_NOFILE (our MAX_FDS)
            _ => [INF, INF],
        };
        write_user(old, v)?;
    }
    Ok(0)
}

fn ticks_to_tv(t: u64) -> [u64; 2] {
    let us = t * 10_000_000_000 / crate::interrupts::TICKS_PER_SEC_X10000;
    [us / 1_000_000, us % 1_000_000]
}

fn sys_getrusage(who: u64, buf: u64) -> SysResult {
    let t = if who == 0 { process::with_current(|p| p.cpu_ticks) } else { 0 };
    let mut v = [0u64; 18];
    v[0..2].copy_from_slice(&ticks_to_tv(t)); // ru_utime (we don't split user/system)
    write_user(buf, v)?;
    Ok(0)
}

fn sys_times(buf: u64) -> SysResult {
    let t = process::with_current(|p| p.cpu_ticks);
    if buf != 0 { write_user(buf, [t, 0u64, 0, 0])?; }
    Ok(timer::ticks())
}

fn sys_sysinfo(buf: u64) -> SysResult {
    let f = crate::frame::stats();
    let (total, used) = (f.total_frames * 4096, (f.total_frames - f.free_frames) * 4096);
    let mut b = [0u8; 112];
    let up = timer::uptime_ms() / 1000;
    b[0..8].copy_from_slice(&up.to_le_bytes());
    b[32..40].copy_from_slice(&total.to_le_bytes());                     // totalram
    b[40..48].copy_from_slice(&total.saturating_sub(used).to_le_bytes()); // freeram
    b[80..82].copy_from_slice(&(process::process_count() as u16).to_le_bytes());
    b[104..108].copy_from_slice(&1u32.to_le_bytes());                    // mem_unit
    user_slice_mut(buf, 112)?.copy_from_slice(&b);
    Ok(0)
}

/// syslog(2) (glibc/musl `klogctl`): read or clear the kernel log (klog.rs).
fn sys_syslog(action: u64, buf: u64, len: u64) -> SysResult {
    let len = (len as i64).max(0) as usize;
    match crate::klog::syslog(action, len)? {
        crate::klog::SyslogResult::Value(v) => Ok(v as u64),
        crate::klog::SyslogResult::Data(d) => {
            if d.is_empty() { return Ok(0); }
            user_slice_mut(buf, d.len() as u64)?.copy_from_slice(&d);
            Ok(d.len() as u64)
        }
    }
}

fn sys_clock_nanosleep(clock: u64, flags: u64, req: u64) -> SysResult {
    const TIMER_ABSTIME: u64 = 1;
    let [sec, nsec]: [u64; 2] = read_user(req)?;
    let want = sec * 1_000_000_000 + nsec;
    let rel_ns = if flags & TIMER_ABSTIME != 0 {
        let now = if clock == 0 { crate::time::realtime_ns() } else { crate::time::monotonic_ns() };
        want.saturating_sub(now)
    } else { want };
    process::sleep_until_ns(crate::time::monotonic_ns().saturating_add(rel_ns)).map(|_| 0)
}

// ---------------- sendmsg / recvmsg / sendfile ----------------

/// (name ptr, name len, iovecs) from a user `struct msghdr`.
fn read_msghdr(msg: u64) -> Result<(u64, u64, Vec<(u64, u64)>), i64> {
    let h: [u64; 7] = read_user(msg)?;
    let (name, namelen, iov, iovlen) = (h[0], h[1] & 0xffff_ffff, h[2], h[3]);
    if iovlen > 1024 { return Err(EMSGSIZE); }
    let mut v = Vec::new();
    for i in 0..iovlen {
        let [base, len]: [u64; 2] = read_user(iov + i * 16)?;
        v.push((base, len));
    }
    Ok((name, namelen, v))
}

fn sys_sendmsg(fd: u64, msg: u64) -> SysResult {
    let id = socket_of(fd)?;
    let (name, namelen, iov) = read_msghdr(msg)?;
    let to = if name != 0 && namelen > 0 { Some(read_sockaddr(name, namelen)?) } else { None };
    let mut data = Vec::new();
    for (base, len) in iov { data.extend_from_slice(user_slice(base, len)?); }
    sock_send(id, &data, to)
}

fn sys_recvmsg(fd: u64, msg: u64, flags: u64) -> SysResult {
    const MSG_DONTWAIT: u64 = 0x40;
    let id = socket_of(fd)?;
    let (name, _, iov) = read_msghdr(msg)?;
    let total: u64 = iov.iter().map(|v| v.1).sum();
    let mut buf = alloc::vec![0u8; total.min(1 << 20) as usize];
    let (n, ip, port) = if flags & MSG_DONTWAIT != 0 {
        crate::net::poll();
        crate::net::recv(id, &mut buf)?.ok_or(EAGAIN)?
    } else {
        sock_recv(id, &mut buf)?
    };
    let mut off = 0;
    for (base, len) in iov {
        if off >= n { break; }
        let k = (len as usize).min(n - off);
        user_slice_mut(base, k as u64)?.copy_from_slice(&buf[off..off + k]);
        off += k;
    }
    if name != 0 { write_sockaddr(name, msg + 8, ip, port)?; }
    write_user(msg + 40, 0u64)?; // msg_controllen
    write_user(msg + 48, 0u32)?; // msg_flags
    Ok(n as u64)
}

fn sys_sendfile(out_fd: u64, in_fd: u64, offp: u64, count: u64) -> SysResult {
    let input = get_file(in_fd)?;
    let output = get_file(out_fd)?;
    let saved = if offp != 0 {
        let off: u64 = read_user(offp)?;
        let mut f = input.lock();
        let s = f.seek(0, 1)?;
        f.seek(off as i64, 0)?;
        Some(s)
    } else { None };
    let mut buf = alloc::vec![0u8; 64 * 1024];
    let mut done = 0u64;
    while done < count {
        let want = ((count - done) as usize).min(buf.len());
        let n = input.lock().read(&mut buf[..want])?;
        if n == 0 { break; }
        let w = write_file(&output, &buf[..n])?;
        done += w;
        if (w as usize) < n { break; }
    }
    if let Some(s) = saved {
        let mut f = input.lock();
        let end = f.seek(0, 1)?;
        f.seek(s as i64, 0)?;
        write_user(offp, end)?;
    }
    Ok(done)
}
