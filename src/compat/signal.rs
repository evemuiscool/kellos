//! Signal frames of 32-bit programs, as Linux's i386 ABI lays them out (debuggers,
//! libunwind and Wine read them). Linux programs get the old `sigframe` for handlers set
//! without SA_SIGINFO and the `rt_sigframe` otherwise; Kellos programs always the latter.
//! When and which signals are delivered is `crate::signal`'s business.
use super::{seg, TASK_SIZE, TRAMPOLINE};
use crate::gdt::{USER_CS, USER_CS32, USER_DS};
use crate::mm::{self, Mm, Vma, PAGE, VM_EXEC, VM_MAYALL, VM_READ};
use crate::process;
use crate::signal::{self, SigAction, SA_RESTORER, SIGSEGV, SIGSYS, UNBLOCKABLE, USER_RFLAGS};
use crate::syscall::{copy_from_user, copy_to_user, read_user, write_user, SyscallFrame};

const SA_SIGINFO: u64 = 4;

// ---------------- the trampoline page ----------------

const TRAMP_SIGRETURN: u64 = TRAMPOLINE;
const TRAMP_RT_SIGRETURN: u64 = TRAMPOLINE + 16;
const TRAMP_KELLOS: u64 = TRAMPOLINE + 32;

/// What handlers return to when their sigaction has no SA_RESTORER (Linux keeps these in
/// its vDSO). One page just past what the program may map or unmap.
pub fn map_trampoline(mm: &Mm) -> Result<(), i64> {
    let mut code = [0u8; 48];
    code[0..8].copy_from_slice(&[0x58, 0xb8, 119, 0, 0, 0, 0xcd, 0x80]); // pop eax; mov eax, sigreturn; int 0x80
    code[16..23].copy_from_slice(&[0xb8, 173, 0, 0, 0, 0xcd, 0x80]); // mov eax, rt_sigreturn; int 0x80
    code[32..39].copy_from_slice(&[0xb8, 15, 0, 0, 0, 0xcd, 0x80]); // the Kellos number
    let mut vm = mm.vm.lock();
    vm.insert(Vma::new(TRAMPOLINE, TRAMPOLINE + PAGE, VM_READ | VM_EXEC | VM_MAYALL));
    mm.update_total(&vm);
    drop(vm);
    mm::fault::poke(mm, TRAMPOLINE, &code).map_err(|_| crate::syscall::errno::ENOMEM)
}

// ---------------- layouts ----------------

/// struct sigcontext_32.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Context {
    gs: u32, fs: u32, es: u32, ds: u32,
    di: u32, si: u32, bp: u32, sp: u32, bx: u32, dx: u32, cx: u32, ax: u32,
    trapno: u32, err: u32, ip: u32, cs: u32, flags: u32, sp_at_signal: u32, ss: u32,
    fpstate: u32, oldmask: u32, cr2: u32,
}

/// struct sigframe_ia32.
#[repr(C)]
#[derive(Clone, Copy)]
struct SigFrame {
    pretcode: u32,
    sig: u32,
    sc: Context,
    /// Where the FPU state was before FXSAVE; kept for the offsets after it.
    fpstate_unused: [u32; 156],
    extramask: u32,
    retcode: [u8; 8],
}

/// struct rt_sigframe_ia32: the handler's three arguments, then what they point to.
#[repr(C)]
#[derive(Clone, Copy)]
struct RtSigFrame {
    pretcode: u32,
    sig: u32,
    pinfo: u32,
    puc: u32,
    info: [u32; 32],
    // struct ucontext_ia32
    uc_flags: u32,
    uc_link: u32,
    uc_stack: [u32; 3],
    mc: Context,
    sigmask: [u32; 2],
    retcode: [u8; 8],
}
const _: () = assert!(core::mem::size_of::<Context>() == 88 && core::mem::size_of::<RtSigFrame>() == 16 + 128 + 116 + 8);

// ---------------- FPU state ----------------

/// struct _fpstate_32: the FNSAVE image (with the status word again and a magic number
/// after it), then the FXSAVE image, which is the one that counts for SSE.
const FP_SIZE: usize = 112 + 512;

#[repr(C, align(16))]
struct Fx([u8; 512]);

/// FXSAVE's one tag bit per register as FNSAVE's two.
fn full_tags(fx: &[u8; 512]) -> u16 {
    let top = (fx[3] >> 3) & 7;
    (0..8u8).fold(0, |tags, r| {
        let tag = if fx[4] & (1 << r) == 0 { 3 } else {
            let st = 32 + 16 * (r.wrapping_sub(top) & 7) as usize;
            let mantissa = u64::from_le_bytes(fx[st..st + 8].try_into().unwrap());
            match u16::from_le_bytes([fx[st + 8], fx[st + 9]]) & 0x7fff {
                0 if mantissa == 0 => 1,
                0 | 0x7fff => 2,
                _ if mantissa >> 63 == 0 => 2,
                _ => 0,
            }
        };
        tags | tag << (2 * r)
    })
}

fn save_fpu() -> [u8; FP_SIZE] {
    let mut fx = Fx([0; 512]);
    unsafe { core::arch::asm!("fxsave64 [{}]", in(reg) fx.0.as_mut_ptr(), options(nostack)) };
    let fx = &fx.0;
    let mut b = [0u8; FP_SIZE];
    let mut word = |i: usize, v: u32| b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
    let half = |at: usize| u16::from_le_bytes([fx[at], fx[at + 1]]) as u32;
    word(0, half(0) | 0xffff_0000); // control
    word(1, half(2) | 0xffff_0000); // status
    word(2, full_tags(fx) as u32 | 0xffff_0000);
    word(3, half(8) | half(10) << 16); // instruction pointer
    word(4, USER_CS32 as u32 | half(6) << 16); // its segment, opcode
    word(5, half(16) | half(18) << 16); // operand pointer
    word(6, USER_DS as u32 | 0xffff_0000);
    for i in 0..8 { b[28 + 10 * i..38 + 10 * i].copy_from_slice(&fx[32 + 16 * i..42 + 16 * i]); }
    b[108..110].copy_from_slice(&fx[2..4]); // status; then magic 0: the FXSAVE image is there
    b[112..].copy_from_slice(fx);
    b
}

/// Put back what `save_fpu` saved; the handler may have changed either half of it (the
/// x87 registers come from the first, like Linux's).
fn restore_fpu(b: &[u8; FP_SIZE]) {
    let mut fx = Fx([0; 512]);
    fx.0.copy_from_slice(&b[112..]);
    fx.0[0..2].copy_from_slice(&b[0..2]);
    fx.0[2..4].copy_from_slice(&b[4..6]);
    let tags = u16::from_le_bytes([b[8], b[9]]);
    fx.0[4] = (0..8).fold(0, |t, r| t | ((tags >> (2 * r) & 3 != 3) as u8) << r);
    for i in 0..8 { fx.0[32 + 16 * i..42 + 16 * i].copy_from_slice(&b[28 + 10 * i..38 + 10 * i]); }
    // Reserved MXCSR bits would #GP. (The last-instruction pointers are 64-bit here.)
    let mxcsr = u32::from_le_bytes(fx.0[24..28].try_into().unwrap()) & 0xffff;
    fx.0[24..28].copy_from_slice(&mxcsr.to_le_bytes());
    fx.0[28..32].fill(0);
    fx.0[12..16].fill(0);
    fx.0[20..24].fill(0);
    unsafe { core::arch::asm!("fxrstor64 [{}]", in(reg) fx.0.as_ptr(), options(nostack)) };
}

// ---------------- delivery ----------------

/// A 64-bit siginfo_t as the 32-bit one.
pub fn siginfo32(sig: u8, info: &[u64; 16]) -> [u32; 32] {
    let mut i = [0u32; 32];
    // si_signo, si_errno, si_code; for SIGSYS si_call_addr, si_syscall, si_arch; for a
    // timer si_timerid, si_overrun, si_value.
    (i[0], i[1], i[2]) = (info[0] as u32, (info[0] >> 32) as u32, info[1] as u32);
    if sig == SIGSYS { (i[3], i[4], i[5]) = (info[2] as u32, info[3] as u32, (info[3] >> 32) as u32); }
    else if i[2] as i32 == signal::SI_TIMER { (i[3], i[4], i[5]) = (info[2] as u32, (info[2] >> 32) as u32, info[3] as u32); }
    else if matches!(sig, 4 | 5 | 7 | 8 | 11) && i[2] as i32 > 0 { i[3] = info[2] as u32; } // a fault's si_addr
    i
}

fn die(sig: u8, why: &str) -> ! {
    crate::serial_println!("[proc] pid {}: 32-bit signal {}: {}", process::current_pid(), sig, why);
    process::exit_current(process::signaled(SIGSEGV))
}

/// `signal::push_frame` for a 32-bit program.
pub fn push_frame(f: &mut SyscallFrame, sig: u8, a: SigAction, ret: u64, rip: u64, info: [u64; 16], trap: signal::Trap) -> u64 {
    let kellos = crate::abi::current() == crate::abi::Abi::Kellos;
    let rt = kellos || a.flags & SA_SIGINFO != 0;
    if a.handler >= TASK_SIZE { die(sig, "bad handler address"); }
    let stack = signal::frame_stack(a.flags, f.user_rsp as u32 as u64, 0);
    let size = if rt { core::mem::size_of::<RtSigFrame>() } else { core::mem::size_of::<SigFrame>() } as u64;
    let Some(fp) = (stack.top as u32 as u64).checked_sub(FP_SIZE as u64 + size + 64) else { die(sig, "no stack") };
    let fp = (fp + size + 32) & !15;
    // As if called: esp + 4 is 16-byte aligned.
    let at = ((fp - size) & !15) - 4;
    if at < stack.limit { die(sig, "no room on the alternate stack"); }

    let s = seg::current();
    let old_mask = signal::block_for_handler(sig, &a);
    let sc = Context {
        gs: s.gs as u32, fs: s.fs as u32, es: s.es as u32, ds: s.ds as u32,
        di: f.rdi as u32, si: f.rsi as u32, bp: f.rbp as u32, sp: f.user_rsp as u32, bx: f.rbx as u32, dx: f.rdx as u32,
        cx: f.ecx as u32, ax: ret as u32, trapno: trap.no as u32, err: trap.err as u32, ip: rip as u32,
        cs: if f.cs == 0 { USER_CS as u32 } else { f.cs as u32 },
        flags: f.r11 as u32, sp_at_signal: f.user_rsp as u32, ss: if f.ss == 0 { USER_DS as u32 } else { f.ss as u32 },
        fpstate: fp as u32, oldmask: old_mask as u32, cr2: trap.cr2 as u32,
    };
    let restorer = |default: u64| if a.flags & SA_RESTORER != 0 && a.restorer != 0 { a.restorer as u32 } else { default as u32 };
    let (info_at, uc_at) = (at + core::mem::offset_of!(RtSigFrame, info) as u64, at + core::mem::offset_of!(RtSigFrame, uc_flags) as u64);
    let r = copy_to_user(fp, &save_fpu()).and_then(|()| if rt {
        write_user(at, RtSigFrame {
            pretcode: restorer(if kellos { TRAMP_KELLOS } else { TRAMP_RT_SIGRETURN }),
            sig: sig as u32, pinfo: info_at as u32, puc: uc_at as u32, info: siginfo32(sig, &info),
            uc_flags: 0, uc_link: 0, uc_stack: [stack.alt.sp as u32, stack.alt.flags, stack.alt.size as u32],
            mc: sc, sigmask: [old_mask as u32, (old_mask >> 32) as u32],
            retcode: [0xb8, 173, 0, 0, 0, 0xcd, 0x80, 0], // how gdb knows the frame
        })
    } else {
        write_user(at, SigFrame {
            pretcode: restorer(TRAMP_SIGRETURN), sig: sig as u32, sc, fpstate_unused: [0; 156],
            extramask: (old_mask >> 32) as u32, retcode: [0x58, 0xb8, 119, 0, 0, 0, 0xcd, 0x80],
        })
    });
    if r.is_err() { die(sig, "no room on the stack"); }
    signal::reset_fpu();

    let d = USER_DS;
    seg::set_current(&seg::Segs { ds: d, es: d, ..s });
    // Also in registers, for handlers compiled with regparm.
    f.rdx = if rt { info_at } else { 0 };
    f.ecx = if rt { uc_at } else { 0 };
    f.user_rsp = at;
    f.rcx = a.handler;
    f.r11 = (f.r11 & !0x500) | 0x202; // no single-step, direction flag clear, interrupts on
    (f.cs, f.ss) = (USER_CS32 as u64, USER_DS as u64);
    sig as u64
}

/// sigreturn: esp is past the frame's `pretcode` and `sig` (the restorer popped it).
pub fn sigreturn(f: &mut SyscallFrame) -> u64 {
    let at = (f.user_rsp as u32).wrapping_sub(8) as u64;
    let Ok(fr) = read_user::<SigFrame>(at) else { die(0, "bad frame in sigreturn") };
    restore(f, &fr.sc, fr.sc.oldmask as u64 | (fr.extramask as u64) << 32)
}

/// rt_sigreturn: esp is past `pretcode`.
pub fn rt_sigreturn(f: &mut SyscallFrame) -> u64 {
    let at = (f.user_rsp as u32).wrapping_sub(4) as u64;
    let Ok(fr) = read_user::<RtSigFrame>(at) else { die(0, "bad frame in rt_sigreturn") };
    let ax = restore(f, &fr.mc, fr.sigmask[0] as u64 | (fr.sigmask[1] as u64) << 32);
    let [sp, flags, size] = fr.uc_stack;
    let _ = signal::sigaltstack(Some(signal::AltStack { sp: sp as u64, flags, size: size as u64 }), f.user_rsp);
    ax
}

fn restore(f: &mut SyscallFrame, c: &Context, mask: u64) -> u64 {
    let cs = c.cs as u16 | 3;
    if cs != USER_CS32 && cs != USER_CS { die(0, "bad code segment in sigreturn"); }
    if c.fpstate != 0 {
        let mut b = [0u8; FP_SIZE];
        if copy_from_user(&mut b, c.fpstate as u64).is_err() { die(0, "bad FPU state in sigreturn"); }
        restore_fpu(&b);
    }
    // Selectors that can't be loaded become null (`Segs::load`).
    let sel = |v: u32| if v as u16 > 3 { v as u16 | 3 } else { 0 };
    seg::set_current(&seg::Segs { gs: sel(c.gs), fs: sel(c.fs), es: sel(c.es), ds: sel(c.ds), ..seg::current() });
    f.rdi = c.di as u64; f.rsi = c.si as u64; f.rbp = c.bp as u64; f.rbx = c.bx as u64; f.rdx = c.dx as u64;
    f.ecx = c.cx as u64;
    f.user_rsp = c.sp as u64;
    f.rcx = c.ip as u64;
    f.r11 = (c.flags as u64 & USER_RFLAGS) | 0x202;
    (f.cs, f.ss) = (cs as u64, USER_DS as u64); // any other ss could make iretq fault
    f.rax = signal::NO_RESTART;
    process::with_current(|p| p.sig.blocked = mask & !UNBLOCKABLE);
    c.ax as u64
}

#[test_case]
fn x87_tags_expand() {
    let mut fx = [0u8; 512];
    fx[3] = 6 << 3; // top = 6: st0 is register 6, st1 register 7
    fx[4] = 0b1100_0000;
    fx[32 + 7] = 0x80; // st0 = 1.0
    fx[32 + 8..32 + 10].copy_from_slice(&0x3fffu16.to_le_bytes()); // st1 = 0.0
    assert_eq!(full_tags(&fx), 0b01_00_11_11_11_11_11_11);
}
