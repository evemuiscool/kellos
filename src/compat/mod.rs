//! 32-bit programs on the 64-bit kernel: the part both 32-bit ABIs share.
//!
//! A 32-bit (ELFCLASS32, EM_386) program runs in the CPU's compatibility mode and has
//! a personality like a 64-bit one (`crate::abi`), chosen the same way, by the Kellos
//! ABI note:
//!
//! - [`kellos32`]: the native Kellos 32-bit ABI (docs/abi32.md). Kellos's own call
//!   numbers (src/abi/kellos32.tbl), 64-bit times and offsets.
//! - [`linux32`]: Linux's i386 ABI (src/abi/linux32.tbl), for unmodified 32-bit Linux
//!   programs: all of their history of 16-bit ids, 32-bit times and socketcall.
//!
//! Both enter the kernel with `int 0x80` (`int80_entry`): number in eax, arguments in
//! ebx, ecx, edx, esi, edi, ebp, result in eax, everything else preserved. The *entry*
//! decides that a call is a 32-bit one, the process's personality which table it uses:
//! so 64-bit code may use `int 0x80` too, and gets the 32-bit calls, as on Linux.
//!
//! Most calls go straight to the 64-bit handler with widened arguments (the tables say
//! how). The others take structures whose layout depends on the word size: those are
//! converted here. A handler reads its structures from user memory, so the 64-bit copy
//! goes into the thread's *scratch area*, an ordinary mapping of the process above
//! 4 GiB, where its own 32-bit code cannot reach (`Scratch`).
//!
//! - entry, dispatch: this file. Segments and TLS descriptors: `seg`.
//! - signal frames: `signal`. Structure conversions both ABIs use: `conv`.
//! - ioctls whose structures differ: `ioctl`.
pub mod conv;
pub mod ioctl;
pub mod kellos32;
pub mod linux32;
pub mod seg;
pub mod signal;

use crate::mm::{self, Vma, VM_MAYALL, VM_READ, VM_WRITE};
use crate::process;
use crate::seccomp::{self, Verdict};
use crate::syscall::errno::*;
use crate::syscall::{self, SysResult, SyscallFrame};
use core::sync::atomic::Ordering;

/// The vector 32-bit system calls use (reserved in `interrupts`' vector allocator).
pub const SYSCALL_VECTOR: u8 = 0x80;

// ---------------- address space ----------------

/// One past the highest address 32-bit code may map: Linux's TASK_SIZE for 32-bit
/// programs on x86_64 (the last two pages stay out of reach).
pub const TASK_SIZE: u64 = 0xFFFF_E000;
/// The signal trampoline page, in the first of those two.
pub const TRAMPOLINE: u64 = TASK_SIZE;
pub const STACK_TOP: u64 = TASK_SIZE;
/// Where position-independent 32-bit programs go (Linux's ELF_ET_DYN_BASE for them).
pub const ET_DYN_BASE: u64 = 0x5655_5000;
/// Scratch areas are above everything 32-bit code can address.
const SCRATCH_BASE: u64 = 1 << 32;
const SCRATCH_END: u64 = SCRATCH_BASE + (1 << 32);
const SCRATCH_SIZE: u64 = 160 * 1024;

/// Does the current process have a 32-bit address space (was it a 32-bit program)?
pub fn current_is_32bit() -> bool { mm::current_mm().is_some_and(|m| m.layout.compat) }

/// Is the current process a 32-bit *Linux* one? What drivers ask whose read() returns
/// records containing longs (Kellos's 32-bit ABI has the 64-bit records).
pub fn current_is_linux32() -> bool { crate::abi::current() == crate::abi::Abi::Linux && current_is_32bit() }

// ---------------- entry ----------------

/// `int 0x80`. The CPU has switched to the task's kernel stack (TSS RSP0) and pushed
/// ss, rsp, rflags, cs, rip; interrupts are off (an interrupt gate). Build the same
/// `SyscallFrame` the `syscall` entry does, with the user's registers as they are, and
/// leave through the exit both share (`syscall::return_to_user`).
#[unsafe(naked)]
pub unsafe extern "C" fn int80_entry() {
    core::arch::naked_asm!(
        "cld",
        "push 0",                   // keeps the stack 16-byte aligned at the call
        "push qword ptr [rsp+40]",  // .ss
        "push 0",                   // .er11: cleared, as Linux used to
        "push rcx",                 // .ecx
        "push qword ptr [rsp+40]",  // .cs
        "push qword ptr [rsp+64]",  // .user_rsp
        "push qword ptr [rsp+48]",  // .rcx = rip
        "push qword ptr [rsp+72]",  // .r11 = rflags
        "push rbp", "push rbx", "push r12", "push r13", "push r14", "push r15",
        "push r9", "push r8", "push r10", "push rdx", "push rsi", "push rdi",
        "mov eax, eax",
        "push rax",
        "mov rdi, rsp",
        "call {dispatch}",
        "jmp {exit}",
        dispatch = sym dispatch,
        exit = sym syscall::return_to_user,
    );
}

/// IA32_CSTAR: where AMD CPUs take a `syscall` made by 32-bit code (Intel's raise #UD).
/// Neither 32-bit ABI uses the instruction, so it is ENOSYS; but there must be *something*
/// here, as the CPU arrives in ring 0, still on the user's stack. Nothing is pushed, and
/// interrupts are off (SFMASK). `sysret` without REX.W returns to 32-bit code.
#[unsafe(naked)]
pub unsafe extern "C" fn cstar_entry() {
    core::arch::naked_asm!("mov eax, -38", ".byte 0x0f, 0x07");
}

/// A 32-bit system call's arguments as the registers hold them.
pub type Args = [u32; 6];

fn args(f: &SyscallFrame) -> Args { [f.rbx as u32, f.ecx as u32, f.rdx as u32, f.rsi as u32, f.rdi as u32, f.rbp as u32] }

/// One line of a 32-bit syscall table (generated by build.rs from src/abi/*32.tbl).
#[derive(Clone, Copy)]
pub struct Entry {
    /// The 64-bit handler's number, or `NONE` / `COMPAT`.
    pub handler: u16,
    /// How each argument is widened (the tables' letters).
    pub sig: [u8; 6],
}
/// No such call.
pub const NONE: u16 = u16::MAX;
/// The ABI's own module does it.
pub const COMPAT: u16 = u16::MAX - 1;

/// Widen `a` as `sig` says.
pub fn widen(sig: &[u8; 6], a: &Args) -> [u64; 6] {
    let mut out = [0u64; 6];
    let mut reg = 0;
    for (o, s) in out.iter_mut().zip(sig) {
        let Some(&v) = a.get(reg) else { break };
        reg += 1;
        *o = match s {
            b'i' => v as i32 as i64 as u64,
            b'p' => v as u64 * 4096,
            b'l' => { let hi = a.get(reg).copied().unwrap_or(0); reg += 1; v as u64 | (hi as u64) << 32 }
            _ => v as u64,
        };
    }
    out
}

/// Run 64-bit handler `nr`. Not for calls that use the registers (clone, execve,
/// rt_sigreturn): those get the real frame.
pub fn native(nr: u64, a: [u64; 6]) -> SysResult {
    let mut f = SyscallFrame { rax: nr, rdi: a[0], rsi: a[1], rdx: a[2], r10: a[3], r8: a[4], r9: a[5], ..Default::default() };
    syscall::linux_syscall(&mut f, nr)
}

extern "C" fn dispatch(f: &mut SyscallFrame) -> u64 {
    syscall::SYSCALL_COUNT.fetch_add(1, Ordering::Relaxed);
    let nr = f.rax;
    let a = args(f);
    let kellos = crate::abi::current() == crate::abi::Abi::Kellos;
    let table: &[Entry] = if kellos { &kellos32::TABLE } else { &linux32::TABLE };
    let e = table.get(nr as usize).copied().unwrap_or(Entry { handler: NONE, sig: [b'u'; 6] });
    let mut sigsys = None;
    let verdict = if crate::sync::percpu::this_cpu().seccomp.load(Ordering::Relaxed) {
        // A Kellos program is judged by the Kellos (= 64-bit handler) number, see seccomp::check.
        if kellos { seccomp::judge(crate::abi::kellos::handler(nr).unwrap_or(nr), seccomp::AUDIT_ARCH_X86_64, f.rcx, widen(&e.sig, &a)) }
        else { seccomp::judge(nr, seccomp::AUDIT_ARCH_I386, f.rcx, a.map(|v| v as u64)) }
    } else { Verdict::Allow };
    let r = match verdict {
        Verdict::Allow => match e.handler {
            NONE => Err(ENOSYS),
            COMPAT if kellos => kellos32::syscall(f, nr, &a),
            COMPAT => linux32::syscall(f, nr, &a),
            h if kellos && h as u64 >= crate::abi::kellos::KELLOS_ONLY_BASE => {
                let w = widen(&e.sig, &a);
                syscall::kellos_only_syscall(&SyscallFrame { rdi: w[0], rsi: w[1], rdx: w[2], ..Default::default() }, h as u64)
            }
            h => {
                let mut w = widen(&e.sig, &a);
                // A 64-bit program's `int 0x80` gets a result it can hold.
                if h as u64 == syscall::nr::MMAP && !current_is_32bit() { w[3] |= crate::mm::syscalls::MAP_32BIT; }
                native(h as u64, w)
            }
        },
        Verdict::Errno(e) => Err(e),
        Verdict::Trap(t) => { sigsys = Some(t); Err(ENOSYS) }
    };
    let ret = match r { Ok(v) => v, Err(e) => (-e) as u64 };
    if syscall::STRACE_USED.load(Ordering::Relaxed) { trace(nr, &a, ret, kellos); }
    if crate::sync::percpu::softirq_pending_fast() { crate::softirq::run_pending(false); }
    match sigsys {
        Some(t) => crate::signal::deliver_sigsys(f, t),
        None => crate::signal::deliver(f, ret),
    }
}

/// KELLOS_STRACE for 32-bit calls (see `syscall::strace`): level 1 logs failures, 2 all.
fn trace(nr: u64, a: &Args, ret: u64, kellos: bool) {
    let (level, name) = process::with_current(|p| (p.strace, if p.strace != 0 { p.name.clone() } else { Default::default() }));
    let failed = (ret as i64) < 0 && (ret as i64) > -4096;
    if level == 0 || level == 1 && !failed { return; }
    // The first two arguments that are paths are worth more than their addresses.
    let path = |v: u32| syscall::read_cstr(v as u64, 4096).ok()
        .filter(|s| s.len() > 2 && s.len() < 256 && s.bytes().all(|b| (0x20..0x7f).contains(&b)));
    let text = path(a[0]).or_else(|| path(a[1]));
    crate::serial_println!("[strace32] {} {}: {}{}({:#x}, {:#x}, {:#x}, {:#x}, {:#x}) {:?} = {}", process::current_pid(), name,
        if kellos { "k" } else { "" }, nr, a[0], a[1], a[2], a[3], a[4], text.as_deref().unwrap_or(""), if failed { ret as i64 } else { ret as u32 as i64 });
}

// ---------------- the scratch area ----------------

/// Space in user memory for the 64-bit copies of a call's structures, gone when the
/// call returns. The area behind it is the thread's own (made on first use), so calls
/// never share it, even a vfork child's with its parent's.
pub struct Scratch { base: u64, used: u64 }

impl Scratch {
    pub fn new() -> Result<Scratch, i64> {
        let have = process::with_current(|p| p.compat_scratch);
        if have != 0 { return Ok(Scratch { base: have, used: 0 }); }
        let mm = mm::current_mm().ok_or(EFAULT)?;
        let mut vm = mm.vm.lock();
        let base = vm.find_free(SCRATCH_SIZE, SCRATCH_BASE, SCRATCH_END).ok_or(ENOMEM)?;
        vm.insert(Vma::new(base, base + SCRATCH_SIZE, VM_READ | VM_WRITE | VM_MAYALL));
        mm.update_total(&vm);
        drop(vm);
        process::with_current(|p| p.compat_scratch = base);
        Ok(Scratch { base, used: 0 })
    }

    /// `len` bytes, 16-byte aligned, holding whatever an earlier call left.
    pub fn alloc(&mut self, len: u64) -> Result<u64, i64> {
        let at = self.used;
        let end = at.checked_add(len).ok_or(ENOMEM)?;
        if end > SCRATCH_SIZE { return Err(ENOMEM); }
        self.used = end.next_multiple_of(16);
        Ok(self.base + at)
    }

    pub fn put<T: Copy>(&mut self, v: T) -> Result<u64, i64> {
        let p = self.alloc(core::mem::size_of::<T>() as u64)?;
        syscall::write_user(p, v)?;
        Ok(p)
    }

    pub fn put_bytes(&mut self, b: &[u8]) -> Result<u64, i64> {
        let p = self.alloc(b.len() as u64)?;
        syscall::copy_to_user(p, b)?;
        Ok(p)
    }
}

/// The current thread is leaving its address space (exit, execve): unmap its scratch
/// area, as other threads, or a vfork parent, may stay in it.
pub fn release_scratch() {
    let (base, mm) = process::with_current(|p| (core::mem::take(&mut p.compat_scratch), p.space.clone()));
    let Some(mm) = mm.filter(|_| base != 0) else { return };
    let mut vm = mm.vm.lock();
    let dead = vm.remove_range(base, base + SCRATCH_SIZE);
    mm.zap(base, base + SCRATCH_SIZE);
    mm.update_total(&vm);
    drop(vm);
    drop(dead);
}

#[test_case]
fn widening_follows_the_signature() {
    let a = [0xffff_fff6, 0xffff_ffff, 3, 4, 5, 6];
    assert_eq!(widen(b"iuuuuu", &a), [(-10i64) as u64, 0xffff_ffff, 3, 4, 5, 6]);
    assert_eq!(widen(b"uulluu", &a), [0xffff_fff6, 0xffff_ffff, 3 | 4 << 32, 5 | 6 << 32, 0, 0]);
    assert_eq!(widen(b"uuuuip", &a)[5], 6 * 4096);
}
