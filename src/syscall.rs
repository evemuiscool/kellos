//! Linux-compatible system calls (x86_64 ABI).
//!
//! User code runs `syscall` with the number in rax and arguments in
//! rdi, rsi, rdx, r10, r8, r9. The CPU jumps to `syscall_entry` (LSTAR) with
//! rcx = user rip and r11 = user rflags, still on the user stack; the stub switches to
//! the current process's kernel stack, saves registers and calls `dispatch`.
//! Results go back in rax; errors are -errno, exactly like Linux.
//!
//! See SYSCALLS.md for the list. Unknown calls return -ENOSYS and are logged to serial.
use crate::net::unix;
use crate::net::syscalls as net;
use crate::process::{self, USER_END, USER_START};
use crate::seccomp::{self, Verdict};
use crate::task::timer;
use crate::{gdt, memory, pidns, serial_println, signal};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::registers::control::{Cr3, Cr4, Cr4Flags};
use x86_64::registers::model_specific::{Efer, EferFlags, FsBase, GsBase, LStar, SFMask, Star};
use x86_64::registers::rflags::RFlags;
use x86_64::structures::paging::{mapper::TranslateResult, Translate};
use x86_64::VirtAddr;

/// Linux syscall numbers (arch/x86/entry/syscalls/syscall_64.tbl).
pub mod nr {
    pub const SENDFILE: u64 = 40;
    pub const SENDMSG: u64 = 46;
    pub const RECVMMSG: u64 = 299;
    pub const SENDMMSG: u64 = 307;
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
    pub const CAPGET: u64 = 125;
    pub const CAPSET: u64 = 126;
    pub const PERSONALITY: u64 = 135;
    pub const SETFSUID: u64 = 122;
    pub const SETFSGID: u64 = 123;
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
    pub const SECCOMP: u64 = 317;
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
    pub const MUNLOCK: u64 = 150;
    pub const MLOCKALL: u64 = 151;
    pub const MUNLOCKALL: u64 = 152;
    pub const MSYNC: u64 = 26;
    pub const MINCORE: u64 = 27;
    pub const MLOCK2: u64 = 325;
    pub const GETCPU: u64 = 309;
    pub const WAITID: u64 = 247;
    pub const SHMGET: u64 = 29;
    pub const SHMAT: u64 = 30;
    pub const SHMCTL: u64 = 31;
    pub const SHMDT: u64 = 67;
    pub const SEMGET: u64 = 64;
    pub const SEMOP: u64 = 65;
    pub const SEMCTL: u64 = 66;
    pub const SEMTIMEDOP: u64 = 220;
    pub const MEMBARRIER: u64 = 324;
    pub const RSEQ: u64 = 334;
    pub const SETXATTR: u64 = 188; // ..= 199: setxattr, lsetxattr, fsetxattr, getxattr, lgetxattr,
    pub const REMOVEXATTR_LAST: u64 = 199; // fgetxattr, listxattr, llistxattr, flistxattr, removexattr...
    pub const FADVISE64: u64 = 221;
    pub const SET_ROBUST_LIST: u64 = 273;
    pub const GET_ROBUST_LIST: u64 = 274;
    pub const CLONE3: u64 = 435;
    pub const SCHED_SETAFFINITY: u64 = 203;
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
    pub const RT_SIGTIMEDWAIT: u64 = 128;
    pub const TIMER_CREATE: u64 = 222;
    pub const TIMER_SETTIME: u64 = 223;
    pub const TIMER_GETTIME: u64 = 224;
    pub const TIMER_GETOVERRUN: u64 = 225;
    pub const TIMER_DELETE: u64 = 226;
    pub const TKILL: u64 = 200;
    pub const TGKILL: u64 = 234;
    pub const PIPE: u64 = 22;
    pub const PIPE2: u64 = 293;
    pub const EVENTFD: u64 = 284;
    pub const READAHEAD: u64 = 187;
    pub const IOPRIO_SET: u64 = 251;
    pub const IOPRIO_GET: u64 = 252;
    pub const TIMERFD_CREATE: u64 = 283;
    pub const TIMERFD_SETTIME: u64 = 286;
    pub const TIMERFD_GETTIME: u64 = 287;
    pub const SIGNALFD: u64 = 282;
    pub const SIGNALFD4: u64 = 289;
    pub const INOTIFY_INIT: u64 = 253;
    pub const INOTIFY_ADD_WATCH: u64 = 254;
    pub const INOTIFY_RM_WATCH: u64 = 255;
    pub const INOTIFY_INIT1: u64 = 294;
    pub const SCHED_SETPARAM: u64 = 142;
    pub const SCHED_GETPARAM: u64 = 143;
    pub const SCHED_SETSCHEDULER: u64 = 144;
    pub const SCHED_GETSCHEDULER: u64 = 145;
    pub const EVENTFD2: u64 = 290;
    pub const EPOLL_CREATE: u64 = 213;
    pub const EPOLL_WAIT: u64 = 232;
    pub const EPOLL_CTL: u64 = 233;
    pub const EPOLL_PWAIT: u64 = 281;
    pub const EPOLL_CREATE1: u64 = 291;
    pub const EPOLL_PWAIT2: u64 = 441;
    pub const MEMFD_CREATE: u64 = 319;
    pub const SCHED_GET_PRIORITY_MAX: u64 = 146;
    pub const SCHED_GET_PRIORITY_MIN: u64 = 147;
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
    pub const GETSOCKOPT: u64 = 55;
    pub const SOCKETPAIR: u64 = 53;
    pub const READ: u64 = 0;
    pub const PREADV: u64 = 295;
    pub const PWRITEV: u64 = 296;
    pub const CREAT: u64 = 85;
    pub const STATX: u64 = 332;
    pub const CHROOT: u64 = 161;
    pub const PIVOT_ROOT: u64 = 155;
    pub const UNSHARE: u64 = 272;
    pub const SETNS: u64 = 308;
    pub const CLOSE_RANGE: u64 = 436;
    pub const MKNODAT: u64 = 259;
    pub const FALLOCATE: u64 = 285;
    pub const MOUNT: u64 = 165;
    pub const UMOUNT2: u64 = 166;
    pub const SWAPON: u64 = 167;
    pub const SWAPOFF: u64 = 168;
    pub const REBOOT: u64 = 169;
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
    pub const EIDRM: i64 = 43;
    pub const EAGAIN: i64 = 11;
    pub const ENFILE: i64 = 23;
    pub const EBADFD: i64 = 77;
    pub const ENOTSOCK: i64 = 88;
    pub const EDESTADDRREQ: i64 = 89;
    pub const EMSGSIZE: i64 = 90;
    pub const EPROTOTYPE: i64 = 91;
    pub const ENOPROTOOPT: i64 = 92;
    pub const EPROTONOSUPPORT: i64 = 93;
    pub const ESOCKTNOSUPPORT: i64 = 94;
    pub const ENOBUFS: i64 = 105;
    pub const ETOOMANYREFS: i64 = 109;
    pub const EDOM: i64 = 33;
    pub const EOPNOTSUPP: i64 = 95;
    pub const EAFNOSUPPORT: i64 = 97;
    pub const EADDRINUSE: i64 = 98;
    pub const ENETUNREACH: i64 = 101;
    pub const ECONNRESET: i64 = 104;
    pub const EISCONN: i64 = 106;
    pub const ENOTCONN: i64 = 107;
    pub const ETIMEDOUT: i64 = 110;
    pub const EDEADLK: i64 = 35;
    pub const ECONNREFUSED: i64 = 111;
    pub const EHOSTUNREACH: i64 = 113;
    pub const EALREADY: i64 = 114;
    pub const ERFKILL: i64 = 132;
    pub const EPIPE: i64 = 32;
    pub const ELOOP: i64 = 40;
    pub const ENOSPC: i64 = 28;
    pub const EXDEV: i64 = 18;
    pub const EROFS: i64 = 30;
    pub const ENXIO: i64 = 6;
    pub const ENOTBLK: i64 = 15;
    pub const ENODEV: i64 = 19;
    pub const EPROTO: i64 = 71;
    pub const EADDRNOTAVAIL: i64 = 99;
    pub const ENETDOWN: i64 = 100;
    pub const ECONNABORTED: i64 = 103;
    pub const EINPROGRESS: i64 = 115;
    pub const ETXTBSY: i64 = 26;
    pub const EFBIG: i64 = 27;
    pub const EMLINK: i64 = 31;
    pub const EOVERFLOW: i64 = 75;
    pub const ELIBBAD: i64 = 80;
    pub const ENODATA: i64 = 61;
    pub const ENOKEY: i64 = 126;
    /// Kernel-internal (never seen by user space): a sleep was interrupted by a signal
    /// with a handler. Restart the call after the handler if it has SA_RESTART, else EINTR.
    pub const ERESTARTSYS: i64 = 512;
    /// Kernel-internal: EINTR if a handler runs, restart transparently otherwise.
    pub const ERESTARTNOHAND: i64 = 514;
}
use errno::*;
use crate::cred;

pub type SysResult = Result<u64, i64>;

/// The user's registers, saved on every way into the kernel that a signal handler can be
/// run from (`syscall_entry`, `compat::int80_entry`, `interrupts::irq_common`), lowest
/// address first.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct SyscallFrame {
    pub rax: u64, pub rdi: u64, pub rsi: u64, pub rdx: u64, pub r10: u64, pub r8: u64, pub r9: u64,
    pub r15: u64, pub r14: u64, pub r13: u64, pub r12: u64, pub rbx: u64, pub rbp: u64,
    pub r11: u64, pub rcx: u64, pub user_rsp: u64,
    /// The code segment to return to with `iretq`, for interrupts, `int 0x80`, sigreturn
    /// and starting 32-bit programs (src/compat). 0: the call came by `syscall` and leaves
    /// by `sysretq`, so `rcx` and `r11`, here always rip and rflags, are lost to the user.
    pub cs: u64,
    /// The user's rcx, r11 and ss, for the `iretq` way out.
    pub ecx: u64,
    pub er11: u64,
    pub ss: u64,
}
const _: () = assert!(core::mem::size_of::<SyscallFrame>() == 20 * 8); // keeps the stack 16-byte aligned

/// Set the stack the syscall entry switches to on this CPU (on every context switch).
pub fn set_kernel_stack(top: u64) { crate::sync::percpu::this_cpu().kstack_top.store(top, Ordering::Relaxed) }

/// Per CPU: SYSCALL MSRs, and IA32_KERNEL_GS_BASE pointing at this CPU's per-CPU slot
/// (the entry stub finds its stack there).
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
    // NT too: an `iretq` on the way out (execve of a 32-bit program) would fault on it.
    SFMask::write(RFlags::INTERRUPT_FLAG | RFlags::DIRECTION_FLAG | RFlags::TRAP_FLAG | RFlags::NESTED_TASK);
    // Where AMD CPUs take `syscall` from 32-bit code. SYSENTER stays off (its CS MSR is 0).
    const IA32_CSTAR: u32 = 0xc000_0083;
    unsafe { x86_64::registers::model_specific::Msr::new(IA32_CSTAR).write(crate::compat::cstar_entry as *const () as u64) };
    let slot = crate::sync::percpu::slot_addr(crate::sync::percpu::cpu_id());
    x86_64::registers::model_specific::KernelGsBase::write(VirtAddr::new(slot));
}

/// The kernel never uses GS itself (`percpu::cpu_id` reads the GDT), so user space owns
/// the GS base. Only here, where no register is free, is the per-CPU slot reached
/// through IA32_KERNEL_GS_BASE: `swapgs`, save the user rsp in `gs:[8]`, load the
/// kernel stack from `gs:[0]`, push the user rsp, `swapgs` back. Interrupts are off
/// (SFMASK), so nothing can see the swapped state.
#[unsafe(naked)]
unsafe extern "C" fn syscall_entry() {
    core::arch::naked_asm!(
        "swapgs",
        "mov gs:[8], rsp",
        "mov rsp, gs:[0]",
        "push 0", "push 0", "push 0", "push 0", // .ss, .er11, .ecx, .cs
        "push qword ptr gs:[8]",
        "swapgs",
        "push rcx", "push r11",
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "push r9", "push r8", "push r10", "push rdx", "push rsi", "push rdi", "push rax",
        "mov rdi, rsp",
        "call {dispatch}",
        "jmp {exit}",
        dispatch = sym dispatch,
        exit = sym return_to_user,
    );
}

/// The way out of every system call and of interrupts from user mode, and into every new
/// program: rsp points at the `SyscallFrame`, rax is the user's rax, interrupts are off.
#[unsafe(naked)]
pub unsafe extern "C" fn return_to_user() -> ! {
    core::arch::naked_asm!(
        "cmp qword ptr [rsp + {cs}], 0",
        "lea rsp, [rsp + 8]",
        "pop rdi", "pop rsi", "pop rdx", "pop r10", "pop r8", "pop r9",
        "pop r15", "pop r14", "pop r13", "pop r12", "pop rbx", "pop rbp",
        "pop r11",
        "jne 2f",
        "pop rcx",
        "pop rsp",
        "sysretq",
        // [rsp] = rip, user_rsp, cs, ecx, er11, ss: make it rip, cs, rflags, rsp, ss for
        // iretq, one slot up, with rcx and r11 loaded.
        "2:",
        "mov rcx, [rsp + 8]",
        "xchg rcx, [rsp + 32]", // rsp in place; rcx = er11
        "xchg r11, [rsp + 24]", // rflags in place; r11 = ecx
        "xchg rcx, r11",
        "pop qword ptr [rsp]", // to [rsp + 8]: a pop's destination is worked out after it
        "iretq",
        cs = const core::mem::offset_of!(SyscallFrame, cs),
    );
}

pub static SYSCALL_COUNT: AtomicU64 = AtomicU64::new(0);

/// Set once any process has been traced (KELLOS_STRACE=1), so untraced runs never look.
pub static STRACE_USED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Syscall tracing for programs we can't see into (NVIDIA's closed libraries on bare
/// metal, where the kernel log on the USB stick is all there is): run a program with
/// KELLOS_STRACE=1 in its environment and the kernel logs, for it and its children,
/// every syscall that takes a path (with the path), every ioctl, and every call that
/// fails: `[strace] pid name nr(args) [path] = result`. KELLOS_STRACE=2 logs every
/// syscall.
mod strace {
    use super::nr;
    /// The argument holding a path, for syscalls that take one.
    pub fn path_arg(n: u64, a: &[u64; 6]) -> Option<u64> {
        Some(match n {
            nr::OPEN | nr::STAT | nr::LSTAT | nr::ACCESS | nr::READLINK | nr::EXECVE | nr::CHDIR
            | nr::MKDIR | nr::UNLINK | nr::RMDIR | nr::RENAME | nr::CREAT | nr::TRUNCATE
            | nr::STATFS => a[0],
            nr::OPENAT | nr::NEWFSTATAT | nr::FACCESSAT | nr::FACCESSAT2 | nr::READLINKAT
            | nr::STATX | nr::MKDIRAT | nr::UNLINKAT => a[1],
            _ => return None,
        })
    }
    /// NVIDIA RM ioctls ('F', on /dev/nvidiactl or /dev/nvidiaN) carry their own
    /// status inside: decode the object, class or command, and that status (after the
    /// call), as ` [rm control cmd=... status=...]`. Nothing for other ioctls.
    pub fn nv_rm(req: u64, arg: u64) -> alloc::string::String {
        use crate::syscall::read_user;
        if (req >> 8) & 0xff != 0x46 { return alloc::string::String::new(); }
        let (nr, size) = (req & 0xff, (req >> 16) & 0x3fff);
        let w = |i: u64| read_user::<u32>(arg + 4 * i).unwrap_or(0xdead_dead);
        match (nr, size) {
            // NVOS54: hClient hObject cmd flags params(8) paramsSize status
            (0x2a, 0x20) => alloc::format!(" [rm control obj={:#x} cmd={:#x} size={} status={:#x}]", w(1), w(2), w(6), w(7)),
            // NVOS21: hRoot hParent hNew hClass pAllocParms(8) paramsSize status
            (0x2b, 0x20) => alloc::format!(" [rm alloc parent={:#x} new={:#x} class={:#x} status={:#x}]", w(1), w(2), w(3), w(7)),
            // NVOS64: ... pAllocParms(8) pRightsRequested(8) paramsSize flags status
            (0x2b, 0x30) => alloc::format!(" [rm alloc parent={:#x} new={:#x} class={:#x} status={:#x}]", w(1), w(2), w(3), w(10)),
            // NVOS00: hRoot hParent hOld status
            (0x29, 0x10) => alloc::format!(" [rm free obj={:#x} status={:#x}]", w(2), w(3)),
            _ => alloc::format!(" [rm esc {:#x}]", nr),
        }
    }
    /// nvidia-uvm ioctls (/dev/nvidia-uvm, -tools) are bare numbers, no _IOC type
    /// byte, and like RM they return 0 and put the real result (an NV_STATUS) in the
    /// params, at `rmStatus`: decode the name and that status, as
    /// ` [uvm NAME status=...]`. Offsets are from NVIDIA's uvm_ioctl.h (610.43.02,
    /// x86_64), by offsetof(); `<not uvm>` marks a number no UVM ioctl has.
    pub fn nv_uvm(req: u64, arg: u64) -> Option<alloc::string::String> {
        if !(req <= 0x7ff || req == 0x3000_0001 || req == 0x3000_0002) { return None; }
        let (name, off): (&str, u64) = match req {
            0x1 => ("RESERVE_VA", 16), 0x2 => ("RELEASE_VA", 16), 0x3 => ("REGION_COMMIT", 40),
            0x4 => ("REGION_DECOMMIT", 16), 0x5 => ("REGION_SET_STREAM", 40),
            0x6 => ("SET_STREAM_RUNNING", 8), 0x7 => ("SET_STREAM_STOPPED", 264),
            0xa => ("ADD_SESSION", 4), 0xc => ("ENABLE_COUNTERS", 900), 0xd => ("MAP_COUNTER", 32),
            0xe => ("CREATE_EVENT_QUEUE", 36), 0xf => ("REMOVE_EVENT_QUEUE", 4),
            0x10 => ("MAP_EVENT_QUEUE", 48), 0x11 => ("EVENT_CTRL", 12),
            0x14 => ("GET_GPU_UUID_TABLE", 516),
            0x19 => ("REGISTER_GPU_VASPACE", 28), 0x1a => ("UNREGISTER_GPU_VASPACE", 16),
            0x1b => ("REGISTER_CHANNEL", 48), 0x1c => ("UNREGISTER_CHANNEL", 8),
            0x1d => ("ENABLE_PEER_ACCESS", 32), 0x1e => ("DISABLE_PEER_ACCESS", 32),
            0x21 => ("MAP_EXTERNAL_ALLOCATION", 9260), 0x22 => ("FREE", 8), 0x23 => ("MEM_MAP", 16),
            0x25 => ("REGISTER_GPU", 36), 0x26 => ("UNREGISTER_GPU", 16),
            0x27 => ("PAGEABLE_MEM_ACCESS", 4),
            0x2a => ("SET_PREFERRED_LOCATION", 36), 0x2b => ("UNSET_PREFERRED_LOCATION", 16),
            0x2c => ("ENABLE_READ_DUPLICATION", 16), 0x2d => ("DISABLE_READ_DUPLICATION", 16),
            0x2e => ("SET_ACCESSED_BY", 32), 0x2f => ("UNSET_ACCESSED_BY", 32),
            0x33 => ("MIGRATE", 72),
            0x38 => ("TOOLS_INIT_EVENT_TRACKER", 48), 0x39 => ("TOOLS_SET_NOTIFICATION_THRESHOLD", 4),
            0x3a => ("TOOLS_EVENT_QUEUE_ENABLE_EVENTS", 8), 0x3b => ("TOOLS_EVENT_QUEUE_DISABLE_EVENTS", 8),
            0x3c => ("TOOLS_ENABLE_COUNTERS", 8), 0x3d => ("TOOLS_DISABLE_COUNTERS", 8),
            0x3e => ("TOOLS_READ_PROCESS_MEMORY", 32), 0x3f => ("TOOLS_WRITE_PROCESS_MEMORY", 32),
            0x40 => ("TOOLS_GET_PROCESSOR_UUID_TABLE", 8),
            0x41 => ("MAP_DYNAMIC_PARALLELISM_REGION", 32), 0x42 => ("UNMAP_EXTERNAL", 32),
            0x43 => ("TOOLS_FLUSH_EVENTS", 0), 0x44 => ("ALLOC_SEMAPHORE_POOL", 9240),
            0x45 => ("CLEAN_UP_ZOMBIE_RESOURCES", 0), 0x46 => ("PAGEABLE_MEM_ACCESS_ON_GPU", 20),
            0x47 => ("POPULATE_PAGEABLE", 20), 0x48 => ("VALIDATE_VA_RANGE", 16),
            0x49 => ("CREATE_EXTERNAL_RANGE", 16), 0x4a => ("MAP_EXTERNAL_SPARSE", 32),
            0x4b => ("MM_INITIALIZE", 4), 0x4e => ("ALLOC_DEVICE_P2P", 52),
            0x4f => ("CLEAR_ALL_ACCESS_COUNTERS", 0), 0x50 => ("DISCARD", 24),
            0x51 => ("QUERY_RESIDENCY", 76), 0x7ff => ("IS_8_SUPPORTED", 4),
            0x3000_0001 => ("INITIALIZE", 8),
            0x3000_0002 => return Some(" [uvm DEINITIALIZE]".into()),
            _ => return Some(alloc::format!(" [uvm <not uvm> {:#x}]", req)),
        };
        let st = crate::syscall::read_user::<u32>(arg + off).unwrap_or(0xdead_dead);
        let bad = if st != 0 { " <-- FAILED" } else { "" };
        Some(alloc::format!(" [uvm {} status={:#x}{}]", name, st, bad))
    }
    pub fn wanted(n: u64, ret: u64) -> bool {
        (ret as i64) < 0 && (ret as i64) > -4096 || n == nr::IOCTL || matches!(n, nr::MMAP)
    }
}

extern "C" fn dispatch(f: &mut SyscallFrame) -> u64 {
    SYSCALL_COUNT.fetch_add(1, Ordering::Relaxed);
    let (a0, a1, a2, a3, a4, a5) = (f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9);
    let trace_level = if STRACE_USED.load(Ordering::Relaxed) { process::with_current(|p| p.strace) } else { 0 };
    let traced = trace_level != 0;
    let (nr_in, args) = (f.rax, [a0, a1, a2, a3, a4, a5]);
    let path = if traced { strace::path_arg(nr_in, &args).map(|p| read_cstr(p, 4096).unwrap_or_else(|e| alloc::format!("<bad path {}>", e))) } else { None };
    if traced && nr_in == nr::EXECVE {
        // On success there is no return to log.
        serial_println!("[strace] {} {}: execve({:?})", process::current_pid(), process::with_current(|p| p.name.clone()), path.as_deref().unwrap_or(""));
    }
    // The process's personality picks the syscall table (abi.rs). Linux, the common
    // case, costs one per-CPU load and a branch.
    let mut sigsys = None;
    let verdict = if crate::sync::percpu::this_cpu().seccomp.load(Ordering::Relaxed) { seccomp::check(f) } else { Verdict::Allow };
    let r: SysResult = match verdict {
        Verdict::Allow => match crate::abi::current() {
            crate::abi::Abi::Linux => linux_syscall(f, nr_in),
            crate::abi::Abi::Kellos => kellos_syscall(f, nr_in),
        },
        Verdict::Errno(e) => Err(e),
        Verdict::Trap(t) => { sigsys = Some(t); Err(ENOSYS) }
    };
    let ret = match r {
        Ok(v) => v,
        Err(e) => (-e) as u64,
    };
    if traced && (trace_level >= 2 || path.is_some() || strace::wanted(nr_in, ret)) {
        let name = process::with_current(|p| p.name.clone());
        let r = if (ret as i64) < 0 && (ret as i64) > -4096 { alloc::format!("-{}", -(ret as i64)) } else { alloc::format!("{:#x}", ret) };
        match &path {
            Some(p) => serial_println!("[strace] {} {}: {}({:#x}, {:#x}, {:#x}) {:?} = {}", process::current_pid(), name, nr_in, a0, a1, a2, p, r),
            None => serial_println!("[strace] {} {}: {}({:#x}, {:#x}, {:#x}, {:#x}) = {}{}", process::current_pid(), name, nr_in, a0, a1, a2, a3, r,
                                    if nr_in == nr::IOCTL { strace::nv_uvm(a1, a2).unwrap_or_else(|| strace::nv_rm(a1, a2)) } else { alloc::string::String::new() }),
        }
    }
    // A safe point (no locks held): bottom halves raised during the call run now.
    if crate::sync::percpu::softirq_pending_fast() { crate::softirq::run_pending(false); }
    match sigsys {
        Some(t) => signal::deliver_sigsys(f, t),
        None => signal::deliver(f, ret),
    }
}

/// The Kellos syscall table: Kellos number -> handler (`abi::kellos`), then the
/// shared handlers. Numbers without a handler are ENOSYS.
fn kellos_syscall(f: &mut SyscallFrame, n: u64) -> SysResult {
    match crate::abi::kellos::handler(n) {
        Some(h) if h >= crate::abi::kellos::KELLOS_ONLY_BASE => kellos_only_syscall(f, h),
        Some(h) => linux_syscall(f, h),
        None => Err(ENOSYS),
    }
}

/// Kellos-only calls (handlers 1024.., src/abi/kellos.tbl). Only the Kellos table
/// leads here.
pub fn kellos_only_syscall(f: &SyscallFrame, h: u64) -> SysResult {
    use crate::abi::kellos::SYS_KELLOS_ABI_INFO;
    match h {
        SYS_KELLOS_ABI_INFO => crate::abi::info::sys_kellos_abi_info(f.rdi, f.rsi),
        _ => Err(ENOSYS),
    }
}

/// The Linux x86_64 syscall table: syscall `n` with the arguments in `f`.
pub fn linux_syscall(f: &mut SyscallFrame, n: u64) -> SysResult {
    let (a0, a1, a2, a3, a4, a5) = (f.rdi, f.rsi, f.rdx, f.r10, f.r8, f.r9);
    if let Some(r) = crate::vfs::syscalls::dispatch(n, [a0, a1, a2, a3, a4, a5]) { return r; }
    if let Some(r) = crate::vfs::epoll::dispatch(n, [a0, a1, a2, a3, a4, a5]) { return r; }
    Ok(match n {
        nr::MADVISE => crate::mm::syscalls::sys_madvise(a0, a1, a2),
        nr::MLOCK => crate::mm::syscalls::sys_mlock(a0, a1, 0),
        nr::MLOCK2 => crate::mm::syscalls::sys_mlock(a0, a1, a2),
        nr::MUNLOCK => crate::mm::syscalls::sys_munlock(a0, a1),
        nr::MLOCKALL => crate::mm::syscalls::sys_mlockall(a0),
        nr::MUNLOCKALL => crate::mm::syscalls::sys_munlockall(),
        nr::MSYNC => crate::mm::syscalls::sys_msync(a0, a1, a2),
        nr::MINCORE => crate::mm::syscalls::sys_mincore(a0, a1, a2),
        nr::MREMAP => crate::mm::syscalls::sys_mremap(a0, a1, a2, a3, a4),
        nr::REBOOT => sys_reboot(a0, a1, a2),
        nr::SETUID => cred::sys_setid(cred::Which::User, a0),
        nr::SETGID => cred::sys_setid(cred::Which::Group, a0),
        nr::SETREUID => cred::sys_setreid(cred::Which::User, a0, a1),
        nr::SETREGID => cred::sys_setreid(cred::Which::Group, a0, a1),
        nr::SETRESUID => cred::sys_setresid(cred::Which::User, a0, a1, a2),
        nr::SETRESGID => cred::sys_setresid(cred::Which::Group, a0, a1, a2),
        nr::SETFSUID => cred::sys_setfsid(cred::Which::User, a0),
        nr::SETFSGID => cred::sys_setfsid(cred::Which::Group, a0),
        nr::SETGROUPS => cred::sys_setgroups(a0, a1),
        nr::SECCOMP => seccomp::sys_seccomp(a0, a1, a2),
        // Options other than seccomp's are accepted without effect.
        nr::PRCTL => seccomp::prctl(a0, [a1, a2, a3, a4]).or_else(|| crate::cred::prctl(a0, [a1, a2, a3, a4])).unwrap_or(Ok(0)),
        nr::SETPRIORITY | nr::SETRLIMIT | nr::MEMBARRIER => Ok(0),
        nr::SET_ROBUST_LIST => if a1 != 24 { Err(EINVAL) } else { process::with_current(|p| p.robust_list = a0); Ok(0) },
        nr::GET_ROBUST_LIST => sys_get_robust_list(a0, a1, a2),
        nr::UNSHARE => process::unshare(a0),
        nr::SETNS => process::setns(a0, a1),
        nr::SCHED_SETAFFINITY => Ok(0), // accepted, not enforced
        // Scheduling policies: everything runs as SCHED_OTHER; setting one is accepted.
        nr::SCHED_SETSCHEDULER | nr::SCHED_SETPARAM => if (a0 as i64) < 0 { Err(EINVAL) } else { Ok(0) },
        nr::SCHED_GETSCHEDULER => if (a0 as i64) < 0 { Err(EINVAL) } else { Ok(0) },
        nr::SCHED_GETPARAM => if (a0 as i64) < 0 { Err(EINVAL) } else { write_user(a1, 0u32).map(|_| 0) },
        // SCHED_OTHER, SCHED_BATCH, SCHED_IDLE: 0; SCHED_FIFO, SCHED_RR: 1..=99.
        nr::SCHED_GET_PRIORITY_MAX | nr::SCHED_GET_PRIORITY_MIN => match a0 {
            0 | 3 | 5 => Ok(0),
            1 | 2 => Ok(if n == nr::SCHED_GET_PRIORITY_MAX { 99 } else { 1 }),
            _ => Err(EINVAL),
        },
        nr::FUTEX => crate::futex::sys_futex(a0, a1, a2, a3, a4, a5),
        nr::SEMGET => crate::ipc::sem::sys_semget(a0, a1, a2),
        nr::SEMOP => crate::ipc::sem::sys_semtimedop(a0, a1, a2, 0),
        nr::SEMTIMEDOP => crate::ipc::sem::sys_semtimedop(a0, a1, a2, a3),
        nr::SEMCTL => crate::ipc::sem::sys_semctl(a0, a1, a2, a3, crate::ipc::Layout::Wide),
        nr::SHMGET => crate::ipc::shm::sys_shmget(a0, a1, a2),
        nr::SHMAT => crate::ipc::shm::attach(a0 as i32, a1, a2 as u32, false),
        nr::SHMDT => crate::ipc::shm::sys_shmdt(a0),
        nr::SHMCTL => crate::ipc::shm::sys_shmctl(a0, a1, a2, crate::ipc::Layout::Wide),
        nr::RSEQ | nr::GETDENTS => Err(ENOSYS),
        // No extended attributes on any filesystem: reads find none, writes aren't supported.
        n @ nr::SETXATTR..=nr::REMOVEXATTR_LAST => match n {
            191..=193 => Err(ENODATA), // getxattr, lgetxattr, fgetxattr
            194..=196 => Ok(0),        // listxattr, llistxattr, flistxattr: none
            _ => Err(EOPNOTSUPP),
        },
        nr::FADVISE64 => crate::vfs::syscalls::get_file(a0).map(|_| 0), // advice only
        nr::READAHEAD => crate::vfs::syscalls::get_file(a0).map(|_| 0), // a hint: pages are read when used
        // I/O priorities: there is one I/O class; setting is accepted, getting says "none set".
        nr::IOPRIO_SET | nr::IOPRIO_GET => if a0 > 3 { Err(EINVAL) } else { Ok(0) },
        nr::GETPRIORITY => Ok(20), // nice 0
        nr::GETRESUID => cred::sys_getresid(cred::Which::User, a0, a1, a2),
        nr::GETRESGID => cred::sys_getresid(cred::Which::Group, a0, a1, a2),
        nr::GETGROUPS => cred::sys_getgroups(a0, a1),
        nr::CAPGET => sys_capget(a0, a1),
        nr::CAPSET => sys_capset(a0, a1),
        nr::PERSONALITY => Ok(process::with_current(|p| if a0 as u32 == 0xffff_ffff { p.personality } else { core::mem::replace(&mut p.personality, a0 as u32) }) as u64),
        nr::UMASK => Ok(process::with_current(|p| core::mem::replace(&mut p.umask, a0 as u32 & 0o777)) as u64),
        nr::SETSID => pidns::shown_ok(process::with_sched(|s| {
            let tgid = s.procs[&process::current_pid()].tgid;
            // A process group leader can't (its group would straddle two sessions).
            if s.procs.values().any(|p| p.pgid == tgid && p.tgid != tgid) { return Err(EPERM); }
            for t in s.group_threads(tgid) {
                let p = s.procs.get_mut(&t).unwrap();
                p.pgid = tgid;
                p.sid = tgid;
                p.ctty = None;
            }
            Ok(tgid)
        })),
        nr::GETSID => pidns::shown_ok(pidns::arg_or_me(a0).ok_or(ESRCH).and_then(|pid| process::with_sched(|s| {
            let p = s.procs.get(&pid).filter(|p| p.pid != 0 && !p.is_dead()).ok_or(ESRCH)?;
            Ok(if p.sid == 0 { process::INIT_PID.load(Ordering::Relaxed) } else { p.sid })
        }))),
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
        // Every task may run on every online CPU.
        nr::SCHED_GETAFFINITY => { if a1 < 8 { return_err(EINVAL) } else { write_user(a2, crate::sync::percpu::online_mask())?; Ok(8) } }
        nr::GETCPU => {
            if a0 != 0 { write_user(a0, crate::sync::percpu::cpu_id() as u32)?; }
            if a1 != 0 { write_user(a1, 0u32)?; }
            Ok(0)
        }
        nr::SOCKET if a0 == unix::AF_UNIX => unix::sys_socket(a1, a2),
        nr::SOCKET if a0 == crate::net::vsock::AF_VSOCK => crate::net::vsock::sys_socket(a1, a2),
        nr::SOCKET => net::sys_socket(a0, a1, a2),
        nr::SOCKETPAIR if a0 == unix::AF_UNIX => unix::sys_socketpair(a1, a2, a3),
        nr::SOCKETPAIR => Err(EOPNOTSUPP),
        // Calls on a socket: AF_UNIX ones go to net/unix.rs, the rest to the IP stack.
        nr::SENDMSG | nr::RECVMSG | nr::CONNECT | nr::SENDTO | nr::RECVFROM | nr::BIND | nr::LISTEN
        | nr::ACCEPT | nr::ACCEPT4 | nr::SETSOCKOPT | nr::GETSOCKOPT | nr::GETSOCKNAME | nr::GETPEERNAME
        | nr::SHUTDOWN | nr::SENDMMSG | nr::RECVMMSG => match unix::of(a0)? {
            Some((file, s)) => match n {
                nr::SENDMSG => unix::sys_sendmsg(&file, &s, a1, a2),
                nr::RECVMSG => unix::sys_recvmsg(&file, &s, a1, a2),
                nr::CONNECT => unix::sys_connect(&file, &s, a1, a2),
                nr::SENDTO => unix::sys_sendto(&file, &s, a1, a2, a3, a4, a5),
                nr::RECVFROM => unix::sys_recvfrom(&file, &s, a1, a2, a3, a4, a5),
                nr::BIND => unix::sys_bind(&s, a1, a2),
                nr::LISTEN => unix::sys_listen(&s, a1),
                nr::ACCEPT => unix::sys_accept(&file, &s, a1, a2, 0),
                nr::ACCEPT4 => unix::sys_accept(&file, &s, a1, a2, a3),
                nr::SETSOCKOPT => unix::sys_setsockopt(&s, a1, a2, a3, a4),
                nr::GETSOCKOPT => unix::sys_getsockopt(&s, a1, a2, a3, a4),
                nr::GETSOCKNAME => unix::sys_getname(&s, a1, a2, false),
                nr::GETPEERNAME => unix::sys_getname(&s, a1, a2, true),
                nr::SENDMMSG | nr::RECVMMSG => Err(EOPNOTSUPP),
                _ => unix::sys_shutdown(&s, a1),
            },
            None => if let Some((file, s)) = crate::net::vsock::of(a0)? { crate::net::vsock::call(n, &file, &s, [a1, a2, a3, a4, a5]) } else { match n {
                nr::SENDMSG => net::sys_sendmsg(a0, a1, a2),
                nr::RECVMSG => net::sys_recvmsg(a0, a1, a2),
                nr::SENDMMSG => net::sys_sendmmsg(a0, a1, a2, a3),
                nr::RECVMMSG => net::sys_recvmmsg(a0, a1, a2, a3, a4),
                nr::CONNECT => net::sys_connect(a0, a1, a2),
                nr::SENDTO => net::sys_sendto(a0, a1, a2, a3, a4, a5),
                nr::RECVFROM => net::sys_recvfrom(a0, a1, a2, a3, a4, a5),
                nr::BIND => net::sys_bind(a0, a1, a2),
                nr::LISTEN => net::sys_listen(a0, a1),
                nr::ACCEPT => net::sys_accept4(a0, a1, a2, 0),
                nr::ACCEPT4 => net::sys_accept4(a0, a1, a2, a3),
                nr::SETSOCKOPT => net::sys_setsockopt(a0, a1, a2, a3, a4),
                nr::GETSOCKOPT => net::sys_getsockopt(a0, a1, a2, a3, a4),
                nr::GETSOCKNAME => net::sys_getname(a0, a1, a2, false),
                nr::GETPEERNAME => net::sys_getname(a0, a1, a2, true),
                _ => net::sys_shutdown(a0, a1),
            } },
        },
        nr::MMAP => crate::mm::syscalls::sys_mmap(a0, a1, a2, a3, a4 as i64, a5),
        nr::MUNMAP => crate::mm::syscalls::sys_munmap(a0, a1),
        nr::MPROTECT => crate::mm::syscalls::sys_mprotect(a0, a1, a2),
        nr::BRK => crate::mm::syscalls::sys_brk(a0),
        nr::RT_SIGACTION => signal::sys_rt_sigaction(a0, a1, a2, a3),
        nr::RT_SIGPROCMASK => signal::sys_rt_sigprocmask(a0, a1, a2, a3),
        nr::RT_SIGRETURN => signal::sigreturn(f),
        nr::RT_SIGPENDING => signal::sys_rt_sigpending(a0, a1),
        nr::RT_SIGSUSPEND => if a1 != 8 { Err(EINVAL) } else { read_user::<u64>(a0).and_then(|m| signal::sys_sigsuspend(Some(m))) },
        nr::PAUSE => signal::sys_sigsuspend(None),
        nr::SIGALTSTACK => signal::sys_sigaltstack(a0, a1, f.user_rsp),
        nr::ALARM => Ok(signal::set_alarm(a0.saturating_mul(1_000_000), 0).0.div_ceil(1_000_000)),
        nr::SETITIMER => sys_setitimer(a0, a1, a2),
        nr::GETITIMER => sys_getitimer(a0, a1),
        nr::RT_SIGTIMEDWAIT => signal::sys_rt_sigtimedwait(a0, a1, a2, a3),
        nr::TIMER_CREATE => crate::posix_timers::sys_timer_create(a0, a1, a2),
        nr::TIMER_SETTIME => crate::posix_timers::sys_timer_settime(a0, a1, a2, a3),
        nr::TIMER_GETTIME => crate::posix_timers::sys_timer_gettime(a0, a1),
        nr::TIMER_GETOVERRUN => crate::posix_timers::sys_timer_getoverrun(a0),
        nr::TIMER_DELETE => crate::posix_timers::sys_timer_delete(a0),
        nr::TKILL => sys_tgkill(None, a0, a1),
        nr::TGKILL => sys_tgkill(Some(a0), a1, a2),
        nr::SCHED_YIELD => { process::schedule(); Ok(0) }
        nr::NANOSLEEP => sys_nanosleep(a0),
        nr::GETPID => Ok(process::with_current(|p| pidns::shown_in(&p.pid_ns, p.tgid))),
        nr::GETTID => Ok(pidns::my_tid()),
        nr::SET_TID_ADDRESS => Ok(process::set_tid_address(a0)),
        nr::GETPPID => Ok(process::with_current(|p| pidns::shown_in(&p.pid_ns, p.ppid))),
        nr::GETPGRP => Ok(process::with_current(|p| pidns::shown_in(&p.pid_ns, p.pgid))),
        nr::GETPGID => sys_getpgid(a0),
        nr::SETPGID => sys_setpgid(a0, a1),
        nr::GETUID => Ok(crate::userns::shown_uid(process::with_current(|p| p.cred.uid)) as u64),
        nr::GETEUID => Ok(crate::userns::shown_uid(process::with_current(|p| p.cred.euid)) as u64),
        nr::GETGID => Ok(crate::userns::shown_gid(process::with_current(|p| p.cred.gid)) as u64),
        nr::GETEGID => Ok(crate::userns::shown_gid(process::with_current(|p| p.cred.egid)) as u64),
        nr::FORK => process::fork(f),
        // A real vfork: the child borrows the parent's memory (and stack) until it execs
        // or exits, and the parent waits. Programs count on writes the child makes
        // (BusyBox wget's "exec failed" flag).
        nr::VFORK => {
            use process::clone_flags::{CLONE_VFORK, CLONE_VM};
            process::clone(f, &process::CloneArgs { flags: CLONE_VM | CLONE_VFORK, exit_signal: crate::signal::SIGCHLD, ..Default::default() })
        }
        // clone(flags, stack, parent_tid, child_tid, tls) (x86_64 argument order)
        nr::CLONE => {
            if a0 & 0xff > 64 { return_err(EINVAL) } else {
                let args = process::CloneArgs { flags: a0 & !0xff, exit_signal: a0 as u8, stack: a1, parent_tid: a2, child_tid: a3, tls: a4, tls_desc: None };
                process::clone(f, &args)
            }
        }
        nr::CLONE3 => sys_clone3(f, a0, a1),
        nr::EXECVE => sys_execve(f, a0, a1, a2),
        nr::WAIT4 => sys_wait4(a0 as i32 as i64, a1, a2, a3),
        nr::WAITID => sys_waitid(a0, a1, a2, a3, a4, false, false),
        nr::KILL => sys_kill(a0 as i64, a1),
        nr::UNAME => sys_uname(a0),
        nr::ARCH_PRCTL => sys_arch_prctl(a0, a1),
        nr::CLOCK_GETTIME => sys_clock_gettime(a0, a1),
        nr::GETRANDOM => crate::random::sys_getrandom(a0, a1, a2),
        nr::EXIT => process::exit_thread(process::exited(a0)),
        nr::EXIT_GROUP => process::exit_current(process::exited(a0)),
        other => {
            // Log each unknown number once (programs often retry or probe).
            static SEEN: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
            let (w, b) = ((other / 64) as usize % 8, 1u64 << (other % 64));
            if SEEN[w].fetch_or(b, Ordering::Relaxed) & b == 0 {
                serial_println!("[syscall] unimplemented syscall {} (pid {})", other, process::current_pid());
            }
            Err(ENOSYS)
        }
    }?)
}

// ---------------- user memory access ----------------

/// Check that `[ptr, ptr+len)` is user memory the current process may read (or
/// write), and make it present: pages not touched yet are faulted in and copy-on-write
/// pages are copied before the kernel writes to them, so the kernel can then access
/// the range directly. Must not be called holding a spinlock (faulting may sleep).
pub fn check_user(ptr: u64, len: u64, write: bool) -> Result<(), i64> {
    if len == 0 { return Ok(()); }
    let end = ptr.checked_add(len).ok_or(EFAULT)?;
    if ptr < USER_START || end > USER_END { return Err(EFAULT); }
    use crate::mm::pt;
    let l4 = Cr3::read().0;
    let present = memory::with(|m| {
        let mut page = ptr & !0xFFF;
        while page < end {
            let e = pt::get(m, l4, page);
            if e & pt::PRESENT == 0 || e & pt::USER == 0 || (write && e & pt::WRITABLE == 0) { return false; }
            page += 4096;
        }
        true
    });
    if present { return Ok(()); }
    crate::mm::fault::fault_in(ptr, end, write)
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

/// Read `dst.len()` bytes of the current process's memory at `ptr`. Survives the
/// memory being unmapped meanwhile (EFAULT; see uaccess.rs).
pub fn copy_from_user(dst: &mut [u8], ptr: u64) -> Result<(), i64> {
    if dst.is_empty() { return Ok(()); } // the pointer may be anything (even null) when empty
    check_user(ptr, dst.len() as u64, false)?;
    crate::uaccess::copy_from_user(dst, ptr)
}

/// Write `src` to the current process's memory at `ptr`.
pub fn copy_to_user(ptr: u64, src: &[u8]) -> Result<(), i64> {
    if src.is_empty() { return Ok(()); }
    check_user(ptr, src.len() as u64, true)?;
    crate::uaccess::copy_to_user(ptr, src)
}

/// A copy of `len` bytes of user memory (callers bound `len`).
pub fn user_bytes(ptr: u64, len: u64) -> Result<Vec<u8>, i64> {
    if len == 0 { return Ok(Vec::new()); }
    check_user(ptr, len, false)?; // before allocating: `len` may be absurd
    let mut v = alloc::vec![0u8; len as usize];
    crate::uaccess::copy_from_user(&mut v, ptr)?;
    Ok(v)
}

pub fn write_user<T: Copy>(ptr: u64, value: T) -> Result<(), i64> {
    let b = unsafe { core::slice::from_raw_parts(&value as *const T as *const u8, core::mem::size_of::<T>()) };
    copy_to_user(ptr, b)
}

/// `T` must be valid for any bit pattern (integers, arrays and structs of them).
pub fn read_user<T: Copy>(ptr: u64) -> Result<T, i64> {
    let mut v = core::mem::MaybeUninit::<T>::zeroed();
    let b = unsafe { core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, core::mem::size_of::<T>()) };
    copy_from_user(b, ptr)?;
    Ok(unsafe { v.assume_init() })
}

/// Copy a NUL-terminated string out of user memory.
pub fn read_cstr(ptr: u64, max: usize) -> Result<String, i64> {
    let mut out = Vec::new();
    let mut p = ptr;
    let mut chunk = [0u8; 256];
    loop {
        // Never past the end of a page: the string may end just before an unmapped one.
        // (Not from the page's end address: `p` is unchecked here, and the last page has none.)
        let n = (0x1000 - (p & 0xFFF) as usize).min(chunk.len());
        copy_from_user(&mut chunk[..n], p)?;
        if let Some(i) = chunk[..n].iter().position(|&b| b == 0) {
            out.extend_from_slice(&chunk[..i]);
            break;
        }
        out.extend_from_slice(&chunk[..n]);
        if out.len() > max { return Err(ENAMETOOLONG); }
        p += n as u64;
    }
    if out.len() > max { return Err(ENAMETOOLONG); }
    String::from_utf8(out).map_err(|_| EINVAL)
}

/// Linux's limits on what execve takes: each string at most MAX_ARG_STRLEN bytes with
/// its NUL, and argv and envp together, strings and pointers, at most ARG_MAX: a
/// quarter of the default 8 MiB stack limit. (Build tools need them: aclocal runs
/// autom4te through `sh -c` with a command line of many kilobytes, and links can have
/// thousands of arguments.)
pub const MAX_ARG_STRLEN: usize = 32 * 4096;
pub const ARG_MAX: usize = 2 << 20;

/// Copy a NULL-terminated array of string pointers (argv/envp) of `ptr_size`-byte
/// pointers, taking each string and its pointer out of `room` (ARG_MAX for argv and
/// envp together): E2BIG when that runs out or a string is too long, as Linux.
pub fn read_str_array(ptr: u64, ptr_size: u64, room: &mut usize) -> Result<Vec<String>, i64> {
    let mut v = Vec::new();
    if ptr == 0 { return Ok(v); }
    loop {
        let at = ptr + ptr_size * v.len() as u64;
        let p = if ptr_size == 8 { read_user::<u64>(at)? } else { read_user::<u32>(at)? as u64 };
        if p == 0 { return Ok(v); }
        let s = read_cstr(p, MAX_ARG_STRLEN - 1).map_err(|e| if e == ENAMETOOLONG { E2BIG } else { e })?;
        *room = room.checked_sub(s.len() + 1 + ptr_size as usize).ok_or(E2BIG)?;
        v.push(s);
    }
}








fn return_err(e: i64) -> SysResult { Err(e) }


















// ---------------- processes ----------------

fn sys_execve(f: &mut SyscallFrame, path: u64, argv: u64, envp: u64) -> SysResult {
    let path = read_cstr(path, 4096)?;
    let mut room = ARG_MAX;
    let argv = read_str_array(argv, 8, &mut room)?;
    let envp = read_str_array(envp, 8, &mut room)?;
    process::execve(f, &path, argv, envp).map(|_| 0)
}

fn sys_wait4(pid: i64, wstatus: u64, options: u64, rusage: u64) -> SysResult {
    let target = match pid {
        -1 => process::WaitFor::Any,
        0 => process::WaitFor::Group(process::with_current(|p| p.pgid)),
        // A number nobody has: no such child.
        1.. => process::WaitFor::Pid(pidns::arg(pid as u64).unwrap_or(process::Pid::MAX)),
        _ => process::WaitFor::Group(pidns::arg(pid.unsigned_abs()).unwrap_or(process::Pid::MAX)),
    };
    let Some(w) = process::wait_child(target, options & !process::WNOWAIT | process::WEXITED)? else { return Ok(0) };
    if wstatus != 0 { write_user(wstatus, w.status)?; }
    if rusage != 0 { write_rusage(rusage, w.ticks, false)?; }
    Ok(w.shown)
}

/// struct rusage: ru_utime, ru_stime, then 14 longs (we only track CPU time). `narrow`:
/// i386's, with 32-bit longs.
fn write_rusage(ptr: u64, ticks: u64, narrow: bool) -> Result<(), i64> {
    let mut v = [0u64; 18];
    v[0..2].copy_from_slice(&ticks_to_tv(ticks));
    if narrow { write_user(ptr, v.map(|v| v as u32)) } else { write_user(ptr, v) }
}

/// waitid. `narrow_info`, `narrow_usage`: siginfo_t and struct rusage are a 32-bit
/// program's.
pub fn sys_waitid(which: u64, id: u64, info: u64, options: u64, rusage: u64, narrow_info: bool, narrow_usage: bool) -> SysResult {
    let r = waitid(which as u32, id as i32, options as u32 as u64);
    // The siginfo is filled in whatever happened: with zeros if no child was found.
    let (mut head, mut rest) = ([0u32; 3], [0u32; 3]);
    if let Ok(Some(w)) = &r {
        if rusage != 0 { write_rusage(rusage, w.ticks, narrow_usage)?; }
        let (code, status) = wait_code(w.status);
        head = [signal::SIGCHLD as u32, 0, code]; // si_signo, si_errno, si_code
        rest = [w.shown as u32, crate::userns::shown_uid(w.uid), status]; // si_pid, si_uid, si_status
    }
    if info != 0 {
        write_user(info, head)?;
        write_user(info + if narrow_info { 12 } else { 16 }, rest)?;
    }
    r.map(|_| 0)
}

fn waitid(which: u32, id: i32, options: u64) -> Result<Option<process::Waited>, i64> {
    use process::{WaitFor, WCONTINUED, WEXITED, WNOHANG, WNOWAIT, WUNTRACED};
    const STATES: u64 = WEXITED | WUNTRACED | WCONTINUED;
    /// __WNOTHREAD, __WALL, __WCLONE: about threads and clone children; no difference here.
    const LINUX_ONLY: u64 = 0xe000_0000;
    if options & !(STATES | WNOHANG | WNOWAIT | LINUX_ONLY) != 0 || options & STATES == 0 { return Err(EINVAL); }
    let target = match which {
        0 => WaitFor::Any,
        1 if id > 0 => WaitFor::Pid(pidns::arg(id as u64).unwrap_or(process::Pid::MAX)),
        2 if id == 0 => WaitFor::Group(process::with_current(|p| p.pgid)),
        2 if id > 0 => WaitFor::Group(pidns::arg(id as u64).unwrap_or(process::Pid::MAX)),
        3 if id >= 0 => return Err(EBADF), // P_PIDFD: there are no pidfds
        _ => return Err(EINVAL),
    };
    process::wait_child(target, options)
}

/// A wait status as SIGCHLD's si_code and si_status.
fn wait_code(status: i32) -> (u32, u32) {
    const EXITED: u32 = 1;
    const KILLED: u32 = 2;
    const DUMPED: u32 = 3;
    const STOPPED: u32 = 5;
    const CONTINUED: u32 = 6;
    let (low, high) = (status as u32 & 0xff, status as u32 >> 8 & 0xff);
    match low {
        _ if status == 0xffff => (CONTINUED, signal::SIGCONT as u32),
        0 => (EXITED, high),
        0x7f => (STOPPED, high),
        _ => (if low & 0x80 != 0 { DUMPED } else { KILLED }, low & 0x7f),
    }
}

#[test_case]
fn wait_statuses_as_siginfo() {
    let got = [0x0300, 9, 0x8b, 0x137f, 0xffff].map(wait_code);
    assert_eq!(got, [(1, 3), (2, 9), (3, 11), (5, 19), (6, 18)]);
}

fn sys_kill(pid: i64, sig: u64) -> SysResult {
    if sig > 64 { return Err(EINVAL); }
    let sig = sig as u8;
    // Init is the kernel (pid 0 runs it), but programs know it as pid 1: BusyBox
    // poweroff/reboot/halt ask it to shut down with SIGUSR2/SIGTERM/SIGUSR1, like
    // BusyBox init. Only when no user process actually has pid 1.
    let ns = pidns::current();
    if pid == 1 && ns.is_none() && !process::with_sched(|s| s.procs.get(&1).is_some_and(|p| p.is_user() && !p.is_dead())) {
        use crate::power::{request, Action};
        match sig {
            15 => request(Action::Restart),
            10 => request(Action::Halt),
            12 => request(Action::PowerOff),
            _ => {}
        }
        return Ok(0); // other signals: ignored, as init ignores them
    }
    let kernel_id = |nr: i64| pidns::lookup(&ns, nr as u64).map(|p| p as i64).ok_or(ESRCH);
    let pid = match pid { 1.. => kernel_id(pid)?, 0 | -1 => pid, _ => -kernel_id(pid.checked_neg().ok_or(ESRCH)?)? };
    let (me, my_pgid, my_sid, cred) = process::with_current(|p| (p.tgid, p.pgid, p.sid, p.cred.clone()));
    // Unprivileged senders only reach processes of their own uid (SIGCONT: their session).
    let ok = |x: &process::Process| (sig == SIGCONT_NR && x.sid == my_sid) || cred::may_signal(&cred, &x.cred);
    let target = |x: &process::Process| match pid {
        p if p > 0 => x.pid == p as u64 || x.tgid == p as u64,
        0 => x.pgid == my_pgid,
        // Everyone but init and the caller.
        -1 => x.tgid != process::INIT_PID.load(Ordering::Relaxed) && x.tgid != me && pidns::shown_in(&ns, x.pid) != 0
            && !ns.as_ref().is_some_and(|n| n.is_init(x.tgid)),
        p => x.pgid == (-p) as u64,
    };
    // Not even SIGKILL reaches a namespace's init from inside (but that is no error).
    let spared = |x: &process::Process| matches!(sig, process::SIGKILL | signal::SIGSTOP) && ns.as_ref().is_some_and(|n| n.is_init(x.tgid));
    let (allowed, _) = process::signal_where(sig, |x| target(x) && ok(x) && !spared(x));
    if allowed > 0 || process::with_sched(|s| s.procs.values().any(|x| !x.is_dead() && spared(x) && target(x) && ok(x))) { return Ok(0); }
    // Nothing allowed: EPERM if something matched (but 0 for -1, like Linux), else ESRCH.
    let matched = process::with_sched(|s| s.procs.values().any(|x| x.pid != 0 && x.kind != process::Kind::Idle && !x.is_dead() && target(x)));
    match (matched, pid) { (false, _) => Err(ESRCH), (true, -1) => Ok(0), (true, _) => Err(EPERM) }
}

const SIGCONT_NR: u8 = 18;

/// tgkill(tgid, tid, sig) / tkill(tid, sig): a signal for one thread.
fn sys_tgkill(tgid: Option<u64>, tid: u64, sig: u64) -> SysResult {
    if sig > 64 || tid as i64 <= 0 || tgid.is_some_and(|t| t as i64 <= 0) { return Err(EINVAL); }
    let ns = pidns::current();
    let tid = pidns::lookup(&ns, tid).ok_or(ESRCH)?;
    let tgid = match tgid { Some(t) => Some(pidns::lookup(&ns, t).ok_or(ESRCH)?), None => None };
    process::with_sched(|s| {
        let p = s.procs.get(&tid).filter(|p| p.is_user() && !p.is_dead() && tgid.is_none_or(|g| p.tgid == g)).ok_or(ESRCH)?;
        let me = s.procs.get(&process::current_pid()).expect("current task missing");
        if !(cred::may_signal(&me.cred, &p.cred) || (sig == SIGCONT_NR as u64 && me.sid == p.sid)) { return Err(EPERM); }
        let spared = matches!(sig as u8, process::SIGKILL | signal::SIGSTOP) && ns.as_ref().is_some_and(|n| n.is_init(p.tgid));
        if sig != 0 && !spared { s.send_thread_signal(tid, sig as u8); }
        Ok(0)
    })
}

/// clone3(args, size): struct clone_args { flags, pidfd, child_tid, parent_tid,
/// exit_signal, stack, stack_size, tls, set_tid, set_tid_size, cgroup }.
fn sys_clone3(f: &SyscallFrame, args: u64, size: u64) -> SysResult { process::clone(f, &read_clone3(args, size)?) }

pub fn read_clone3(args: u64, size: u64) -> Result<process::CloneArgs, i64> {
    if size < 64 || size > 4096 { return Err(EINVAL); }
    let a: [u64; 8] = read_user(args)?;
    if size > 64 {
        // Fields we don't know must be zero.
        let rest = user_bytes(args + 64, size - 64)?;
        if rest.iter().any(|&b| b != 0) { return Err(E2BIG); }
    }
    let [flags, _pidfd, child_tid, parent_tid, exit_signal, stack, stack_size, tls] = a;
    if exit_signal > 64 || flags & 0xff != 0 || (stack == 0) != (stack_size == 0) { return Err(EINVAL); }
    Ok(process::CloneArgs {
        flags, exit_signal: exit_signal as u8, stack: if stack != 0 { stack.checked_add(stack_size).ok_or(EINVAL)? } else { 0 },
        parent_tid, child_tid, tls, tls_desc: None,
    })
}

/// get_robust_list(tid, head_ptr, len_ptr).
fn sys_get_robust_list(tid: u64, head: u64, len: u64) -> SysResult {
    let tid = pidns::arg_or_me(tid).ok_or(ESRCH)?;
    let h = process::with_sched(|s| s.procs.get(&tid).filter(|p| p.is_user()).map(|p| p.robust_list)).ok_or(ESRCH)?;
    write_user(head, h)?;
    write_user(len, 24u64)?;
    Ok(0)
}

fn sys_getpgid(pid: u64) -> SysResult {
    let pid = pidns::arg_or_me(pid).ok_or(ESRCH)?;
    pidns::shown_ok(process::with_sched(|s| s.procs.get(&pid).filter(|p| p.pid != 0).map(|p| p.pgid).ok_or(ESRCH)))
}

fn sys_setpgid(pid: u64, pgid: u64) -> SysResult {
    let pid = pidns::arg_or_me(pid).ok_or(ESRCH)?;
    let pgid = if pgid == 0 { pid } else { pidns::arg(pgid).ok_or(EPERM)? };
    process::with_sched(|s| {
        let me = process::current_pid();
        let my_tgid = s.procs[&me].tgid;
        let p = s.procs.get(&pid).ok_or(ESRCH)?;
        if p.tgid != my_tgid && p.ppid != my_tgid { return Err(ESRCH); }
        let tgid = p.tgid;
        let pgid = if pgid == pid { tgid } else { pgid };
        // Every thread of the process moves.
        for t in s.group_threads(tgid) { s.procs.get_mut(&t).unwrap().pgid = pgid; }
        Ok(0)
    })
}




// ---------------- misc ----------------

/// reboot(2): write everything back and unmount, then restart, power off or halt
/// (power.rs), at once, like Linux: no processes are asked to exit. The orderly way is
/// `poweroff`/`reboot` without -f, which signal init (`sys_kill`).
fn sys_reboot(magic1: u64, magic2: u64, cmd: u64) -> SysResult {
    const MAGIC1: u64 = 0xfee1_dead;
    const RESTART: u64 = 0x0123_4567;
    const HALT: u64 = 0xcdef_0123;
    const POWER_OFF: u64 = 0x4321_fedc;
    const CAD_ON: u64 = 0x89ab_cdef;
    const CAD_OFF: u64 = 0;
    if magic1 as u32 as u64 != MAGIC1 || ![0x2812_1969, 0x0512_1996, 0x1604_1998, 0x2011_2000].contains(&(magic2 as u32)) {
        return Err(EINVAL);
    }
    match cmd as u32 as u64 {
        CAD_ON | CAD_OFF => return Ok(0),
        RESTART | HALT | POWER_OFF => {}
        _ => return Err(EINVAL),
    }
    crate::power::finish(match cmd as u32 as u64 {
        RESTART => crate::power::Action::Restart,
        POWER_OFF => crate::power::Action::PowerOff,
        _ => crate::power::Action::Halt,
    })
}

fn sys_uname(buf: u64) -> SysResult {
    let mut out = [0u8; 65 * 6];
    let fields: [&[u8]; 6] = [b"kellos", b"kellos", crate::abi::release().as_bytes(), b"#1 kellos", b"x86_64", b"(none)"];
    for (i, f) in fields.iter().enumerate() { out[i * 65..i * 65 + f.len()].copy_from_slice(f); }
    copy_to_user(buf, &out)?;
    Ok(0)
}

fn sys_arch_prctl(code: u64, addr: u64) -> SysResult {
    const ARCH_SET_FS: u64 = 0x1002;
    const ARCH_GET_FS: u64 = 0x1003;
    const ARCH_SET_GS: u64 = 0x1001;
    const ARCH_GET_GS: u64 = 0x1004;
    match code {
        ARCH_SET_FS => {
            if !(USER_START..USER_END).contains(&addr) { return Err(EFAULT); }
            crate::compat::seg::clear_selector(crate::compat::seg::Which::Fs);
            FsBase::write(VirtAddr::new(addr));
            Ok(0)
        }
        ARCH_GET_FS => { write_user(addr, FsBase::read().as_u64())?; Ok(0) }
        // GS: the kernel doesn't use it (see process.rs `gs_base`). Firefox's
        // WebAssembly code addresses its memory through it.
        ARCH_SET_GS => {
            if !(USER_START..USER_END).contains(&addr) && addr != 0 { return Err(EFAULT); }
            crate::compat::seg::clear_selector(crate::compat::seg::Which::Gs);
            GsBase::write(VirtAddr::new(addr));
            Ok(0)
        }
        ARCH_GET_GS => { write_user(addr, GsBase::read().as_u64())?; Ok(0) }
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

/// A user `struct timespec` as nanoseconds: EINVAL for a negative second count or a
/// nanosecond field outside 0..1e9 (Linux timespec64_valid); huge values saturate.
pub fn timespec_ns([sec, nsec]: [u64; 2]) -> Result<u64, i64> {
    if (sec as i64) < 0 || nsec >= 1_000_000_000 { return Err(EINVAL); }
    Ok(sec.saturating_mul(1_000_000_000).saturating_add(nsec))
}

/// A user `struct timeval` as microseconds, validated and saturating like timespec_ns.
pub fn timeval_us([sec, usec]: [u64; 2]) -> Result<u64, i64> {
    if (sec as i64) < 0 || usec >= 1_000_000 { return Err(EINVAL); }
    Ok(sec.saturating_mul(1_000_000).saturating_add(usec))
}

fn sys_nanosleep(req: u64) -> SysResult {
    let ns = timespec_ns(read_user(req)?)?;
    process::sleep_until_ns(crate::time::monotonic_ns().saturating_add(ns)).map(|_| 0)
}

// ---------------- timers ----------------

fn sys_setitimer(which: u64, new: u64, old: u64) -> SysResult {
    if which != 0 { return Err(EINVAL); } // ITIMER_REAL only
    let [is, ius, vs, vus]: [u64; 4] = read_user(new)?;
    let (value, interval) = (timeval_us([vs, vus])?, timeval_us([is, ius])?);
    let (left, iv) = signal::set_alarm(value, interval);
    if old != 0 { write_user(old, [iv / 1_000_000, iv % 1_000_000, left / 1_000_000, left % 1_000_000])?; }
    Ok(0)
}

fn sys_getitimer(which: u64, cur: u64) -> SysResult {
    if which != 0 { return Err(EINVAL); }
    let (left, iv) = signal::get_alarm();
    write_user(cur, [iv / 1_000_000, iv % 1_000_000, left / 1_000_000, left % 1_000_000])?;
    Ok(0)
}
















fn sys_prlimit(pid: u64, resource: u64, new: u64, old: u64) -> SysResult {
    if pidns::arg_or_me(pid) != Some(process::current_pid()) { return Err(ESRCH); }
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
    let (st, sf) = crate::mm::swap::totals();
    b[64..72].copy_from_slice(&(st * 4096).to_le_bytes());                // totalswap
    b[72..80].copy_from_slice(&(sf * 4096).to_le_bytes());                // freeswap
    b[80..82].copy_from_slice(&(process::process_count() as u16).to_le_bytes());
    b[104..108].copy_from_slice(&1u32.to_le_bytes());                    // mem_unit
    copy_to_user(buf, &b)?;
    Ok(0)
}

/// syslog(2) (glibc/musl `klogctl`): read or clear the kernel log (klog.rs).
fn sys_syslog(action: u64, buf: u64, len: u64) -> SysResult {
    let len = (len as i64).max(0) as usize;
    match crate::klog::syslog(action, len)? {
        crate::klog::SyslogResult::Value(v) => Ok(v as u64),
        crate::klog::SyslogResult::Data(d) => {
            if d.is_empty() { return Ok(0); }
            copy_to_user(buf, &d)?;
            Ok(d.len() as u64)
        }
    }
}

fn sys_clock_nanosleep(clock: u64, flags: u64, req: u64) -> SysResult {
    const TIMER_ABSTIME: u64 = 1;
    let want = timespec_ns(read_user(req)?)?;
    let rel_ns = if flags & TIMER_ABSTIME != 0 {
        let now = if clock == 0 { crate::time::realtime_ns() } else { crate::time::monotonic_ns() };
        want.saturating_sub(now)
    } else { want };
    process::sleep_until_ns(crate::time::monotonic_ns().saturating_add(rel_ns)).map(|_| 0)
}

// ---------------- sendmsg / recvmsg / sendfile ----------------



/// Linux capability header versions (linux/capability.h): v1 has one 32-bit data struct,
/// v2 and v3 two.
const CAP_V1: u32 = 0x1998_0330;
const CAP_V2: u32 = 0x2007_1026;
const CAP_V3: u32 = 0x2008_0522;

/// The capability header's version: Ok(number of data structs), or EINVAL after writing
/// the preferred version back (what libcap probes with).
fn cap_header(hdrp: u64) -> Result<(usize, i32), i64> {
    let (version, pid): (u32, i32) = read_user(hdrp)?;
    match version {
        CAP_V1 => Ok((1, pid)),
        CAP_V2 | CAP_V3 => Ok((2, pid)),
        _ => { write_user(hdrp, CAP_V3)?; Err(EINVAL) }
    }
}

/// capget(2): this process's (or another's) effective, permitted and inheritable sets.
/// kellos keeps them (fork inherits, capset lowers) but does not enforce them.
fn sys_capget(hdrp: u64, datap: u64) -> SysResult {
    let (n, pid) = match cap_header(hdrp) {
        Ok(v) => v,
        Err(e) if e == EINVAL && datap == 0 => return Ok(0), // a version probe
        Err(e) => return Err(e),
    };
    if pid < 0 { return Err(EINVAL); }
    let caps = if pid == 0 { process::with_current(|p| p.caps) }
               else { pidns::arg(pid as u64).and_then(|pid| process::with_sched(|s| s.procs.get(&pid).map(|p| p.caps))).ok_or(ESRCH)? };
    if datap == 0 { return Ok(0); }
    for i in 0..n {
        let w = |c: u64| (c >> (32 * i)) as u32;
        write_user(datap + 12 * i as u64, [w(caps[0]), w(caps[1]), w(caps[2])])?;
    }
    Ok(0)
}

/// capset(2) on the calling process: permitted may only shrink, effective and
/// inheritable must stay within it.
fn sys_capset(hdrp: u64, datap: u64) -> SysResult {
    let (n, pid) = cap_header(hdrp)?;
    if pid < 0 || pidns::arg_or_me(pid as u64) != Some(process::current_pid()) { return Err(EPERM); }
    let mut new = [0u64; 3];
    for i in 0..n {
        let d: [u32; 3] = read_user(datap + 12 * i as u64)?;
        for k in 0..3 { new[k] |= (d[k] as u64) << (32 * i); }
    }
    process::with_current(|p| {
        let [eff, perm, inh] = new;
        let old_perm = p.caps[1];
        if perm & !old_perm != 0 || eff & !perm != 0 { return Err(EPERM); }
        // Inheritable may only gain bits the old permitted set held (no CAP_SETPCAP model).
        if inh & !(p.caps[2] | old_perm) != 0 { return Err(EPERM); }
        // v1 callers only see the low 32 bits: keep the high ones as they were.
        let keep = if n == 1 { 0xffff_ffff_0000_0000 } else { 0 };
        p.caps = [(p.caps[0] & keep) | eff, (old_perm & keep) | perm, (p.caps[2] & keep) | inh];
        Ok(0)
    })
}
