//! Kellos's own 32-bit ABI (docs/abi32.md, src/abi/kellos32.tbl): the native calls of a
//! 32-bit program with the Kellos ABI note. It has no history to carry: the numbers are
//! the 64-bit Kellos ones, and so are all structures without pointers in them (64-bit
//! times, offsets, sizes), so nearly every call goes straight to its handler. Here are
//! the rest: structures with pointers, and calls about registers.
use super::{conv, native, seg, signal as sig32, Args, Entry, COMPAT, NONE};
use crate::process;
use crate::syscall::errno::*;
use crate::syscall::{nr, write_user, SysResult, SyscallFrame};

include!(concat!(env!("OUT_DIR"), "/kellos32_syscalls.rs"));

/// clone's thread pointer: a plain address, which the new thread finds through %gs.
fn tls(flags: u64, base: u64) -> Result<Option<(usize, u64, u16)>, i64> {
    if flags & process::clone_flags::CLONE_SETTLS == 0 { return Ok(None); }
    let base = u32::try_from(base).map_err(|_| EPERM)?;
    Ok(Some((seg::KELLOS_GS, seg::kellos_tls(base), seg::tls_selector(seg::KELLOS_GS))))
}

/// arch_prctl: the thread pointers. The kernel keeps a descriptor for each and loads the
/// segment register; programs never see selectors.
fn arch_prctl(code: u32, addr: u32) -> SysResult {
    const SET_GS: u32 = 0x1001;
    const SET_FS: u32 = 0x1002;
    const GET_FS: u32 = 0x1003;
    const GET_GS: u32 = 0x1004;
    let slot = match code { SET_GS | GET_GS => seg::KELLOS_GS, SET_FS | GET_FS => seg::KELLOS_FS, _ => return Err(EINVAL) };
    let mut s = seg::current();
    if matches!(code, GET_FS | GET_GS) {
        write_user(addr as u64, seg::base_of(s.tls[slot]))?;
        return Ok(0);
    }
    s.tls[slot] = seg::kellos_tls(addr);
    *if slot == seg::KELLOS_GS { &mut s.gs } else { &mut s.fs } = seg::tls_selector(slot);
    seg::set_current(&s);
    Ok(0)
}

/// Kellos 32-bit call `n`, one of the table's `compat` ones.
pub fn syscall(f: &mut SyscallFrame, n: u64, a: &Args) -> SysResult {
    let [a0, a1, a2, a3, a4, _] = *a;
    match n {
        // The one result wider than a register: edx:eax, a negative errno included.
        nr::LSEEK => {
            let r = native(nr::LSEEK, [a0 as u64, a1 as u64 | (a2 as u64) << 32, a3 as u64, 0, 0, 0]);
            f.rdx = r.map_or(u32::MAX as u64, |v| v >> 32);
            r.map(|v| v & 0xffff_ffff)
        }
        nr::READV | nr::WRITEV => conv::vectored(n, a0, a1, a2, 0),
        nr::PREADV | nr::PWRITEV => conv::vectored(n, a0, a1, a2, a3 as u64 | (a4 as u64) << 32),
        nr::SENDMSG => conv::sendmsg(a0, a1, a2),
        nr::RECVMSG => conv::recvmsg(a0, a1, a2, false),
        nr::SENDMMSG => conv::sendmmsg(a0, a1, a2, a3),
        nr::RECVMMSG => conv::recvmmsg(a0, a1, a2, a3, false),
        nr::EXECVE => conv::execve(f, a0, a1, a2),
        nr::FORK => process::fork(f),
        nr::VFORK => conv::vfork(f),
        // clone(flags, stack, parent_tid, child_tid, tls), as on 64-bit Kellos.
        nr::CLONE => {
            if a0 & 0xff > 64 { return Err(EINVAL); }
            process::clone(f, &process::CloneArgs {
                flags: (a0 & !0xff) as u64, exit_signal: a0 as u8, stack: a1 as u64,
                parent_tid: a2 as u64, child_tid: a3 as u64, tls: 0, tls_desc: tls(a0 as u64, a4 as u64)?,
            })
        }
        nr::CLONE3 => {
            let mut c = crate::syscall::read_clone3(a0 as u64, a1 as u64)?;
            c.tls_desc = tls(c.flags, c.tls)?;
            process::clone(f, &c)
        }
        nr::WAITID => crate::syscall::sys_waitid(a0 as u64, a1 as u64, a2 as u64, a3 as u64, a4 as u64, true, false),
        nr::TIMER_CREATE => conv::timer_create(a0, a1, a2),
        nr::RT_SIGACTION => conv::rt_sigaction(a0, a1, a2, a3),
        nr::RT_SIGRETURN => Ok(sig32::rt_sigreturn(f)),
        nr::SIGALTSTACK => conv::sigaltstack(f, a0, a1),
        nr::SET_ROBUST_LIST => conv::set_robust_list(a0, a1),
        nr::GET_ROBUST_LIST => conv::get_robust_list(a0, a1, a2),
        nr::ARCH_PRCTL => arch_prctl(a0, a1),
        nr::SECCOMP => conv::seccomp(a0, a1, a2),
        nr::PRCTL => conv::prctl(a),
        _ => Err(ENOSYS),
    }
}

#[test_case]
fn numbers_are_the_64_bit_ones() {
    for (n, e) in TABLE.iter().enumerate().filter(|(_, e)| e.handler != NONE) {
        let h = crate::abi::kellos::handler(n as u64);
        assert!(h.is_some() && (e.handler == COMPAT || h == Some(e.handler as u64)), "Kellos 32-bit call {}", n);
    }
}
