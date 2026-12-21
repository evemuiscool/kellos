//! Conversions both 32-bit ABIs need: the structures with pointers and sizes in them
//! (iovec, msghdr and its control messages, sigaction, argument vectors), whose C
//! layout is the same for both. All other structures are the 64-bit ones in the Kellos
//! ABI, and `linux32`'s business in Linux's.
use super::{native, Scratch};
use crate::process;
use crate::signal::{self, SigAction};
use crate::syscall::errno::*;
use crate::syscall::{copy_to_user, nr, read_cstr, read_user, user_bytes, write_user, SysResult, SyscallFrame};
use alloc::vec::Vec;

const MAX_IOV: u32 = 1024;

/// Copy a 32-bit iovec array into 64-bit ones.
fn iovecs(s: &mut Scratch, iov: u32, n: u32, too_many: i64) -> Result<u64, i64> {
    if n > MAX_IOV { return Err(too_many); }
    let v = user_bytes(iov as u64, n as u64 * 8)?;
    let mut out = Vec::with_capacity(n as usize * 16);
    for e in v.chunks_exact(8) {
        let len = u32::from_le_bytes(e[4..8].try_into().unwrap());
        if len as i32 <= -1 { return Err(EINVAL); } // a negative ssize_t
        out.extend_from_slice(&e[0..4]);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(len as u64).to_le_bytes());
    }
    s.put_bytes(&out)
}

/// readv, writev, preadv, pwritev (64-bit call `nr`; `off` for the last two).
pub fn vectored(call: u64, fd: u32, iov: u32, n: u32, off: u64) -> SysResult {
    let mut s = Scratch::new()?;
    let v = iovecs(&mut s, iov, n, EINVAL)?;
    native(call, [fd as u64, v, n as u64, off, 0, 0])
}

// ---------------- messages ----------------

/// `struct msghdr`: name, namelen, iov, iovlen, control, controllen, flags.
type Msg32 = [u32; 7];
/// sizeof(struct cmsghdr) and the alignment of control messages, 32- and 64-bit.
const CMSG32: usize = 12;
const CMSG64: usize = 16;
/// Most control data converted in one message (Linux's optmem_max is 20 KiB).
const MAX_CONTROL: u32 = 20 * 1024;
const SOL_SOCKET: u32 = 1;
const SO_TIMESTAMP: u32 = 29;

fn word(b: &[u8], at: usize) -> u32 { u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) }

/// 32-bit control messages as 64-bit ones.
fn control_to_64(c: &[u8]) -> Result<Vec<u8>, i64> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + CMSG32 <= c.len() {
        let len = word(c, at) as usize;
        if len < CMSG32 || len > c.len() - at { return Err(EINVAL); }
        let data = &c[at + CMSG32..at + len];
        out.extend_from_slice(&((CMSG64 + data.len()) as u64).to_le_bytes());
        out.extend_from_slice(&c[at + 4..at + 12]); // level, type
        out.extend_from_slice(data);
        out.resize(out.len().next_multiple_of(8), 0);
        at += len.next_multiple_of(4);
    }
    Ok(out)
}

/// 64-bit control messages as 32-bit ones. Returns them and whether all fitted in `room`;
/// received descriptors that didn't are handed to `close`.
fn control_to_32(c: &[u8], room: usize, time32: bool, mut close: impl FnMut(u32)) -> (Vec<u8>, bool) {
    const SCM_RIGHTS: u32 = 1;
    let mut fits = true;
    let mut out = Vec::new();
    let mut at = 0;
    while at + CMSG64 <= c.len() {
        let len = u64::from_le_bytes(c[at..at + 8].try_into().unwrap()) as usize;
        if len < CMSG64 || len > c.len() - at { break; }
        let mut data = c[at + CMSG64..at + len].to_vec();
        if time32 && word(c, at + 8) == SOL_SOCKET && word(c, at + 12) == SO_TIMESTAMP && data.len() == 16 {
            data.copy_within(8..12, 4); // a struct timeval: the low halves
            data.truncate(8);
        }
        if word(c, at + 8) == SOL_SOCKET && word(c, at + 12) == SCM_RIGHTS {
            let n = (room.saturating_sub(out.len() + CMSG32) / 4 * 4).min(data.len());
            for fd in data[n..].chunks_exact(4) { close(word(fd, 0)); }
            if n < data.len() { fits = false; }
            data.truncate(n);
            if n == 0 { at += len.next_multiple_of(8); continue; }
        } else if out.len() + CMSG32 + data.len() > room { fits = false; at += len.next_multiple_of(8); continue; }
        out.extend_from_slice(&((CMSG32 + data.len()) as u32).to_le_bytes());
        out.extend_from_slice(&c[at + 8..at + 16]);
        out.extend_from_slice(&data);
        out.resize(out.len().next_multiple_of(4).min(room), 0);
        at += len.next_multiple_of(8);
    }
    (out, fits)
}

pub fn sendmsg(fd: u32, msg: u32, flags: u32) -> SysResult {
    let h: Msg32 = read_user(msg as u64)?;
    let mut s = Scratch::new()?;
    let iov = iovecs(&mut s, h[2], h[3], EMSGSIZE)?;
    let (ctl, ctllen) = if h[4] != 0 && h[5] != 0 {
        if h[5] > MAX_CONTROL { return Err(ENOBUFS); }
        let c = control_to_64(&user_bytes(h[4] as u64, h[5] as u64)?)?;
        (s.put_bytes(&c)?, c.len() as u64)
    } else { (0, 0) };
    let m = s.put([h[0] as u64, h[1] as u64, iov, h[3] as u64, ctl, ctllen, h[6] as u64])?;
    native(nr::SENDMSG, [fd as u64, m, flags as u64, 0, 0, 0])
}

pub fn recvmsg(fd: u32, msg: u32, flags: u32, time32: bool) -> SysResult {
    const MSG_CTRUNC: u32 = 8;
    let h: Msg32 = read_user(msg as u64)?;
    let mut s = Scratch::new()?;
    let iov = iovecs(&mut s, h[2], h[3], EMSGSIZE)?;
    let room = if h[4] == 0 { 0 } else { h[5].min(MAX_CONTROL) };
    // Room for the same messages with their larger headers and padding.
    let room64 = if room == 0 { 0 } else { room as u64 + 64 };
    let ctl = if room != 0 { s.alloc(room64)? } else { 0 };
    let m = s.put([h[0] as u64, h[1] as u64, iov, h[3] as u64, ctl, room64, 0])?;
    let r = native(nr::RECVMSG, [fd as u64, m, flags as u64, 0, 0, 0])?;
    let out: [u64; 7] = read_user(m)?;
    let mut mflags = out[6] as u32;
    let mut used = 0;
    if room != 0 {
        let (c, all) = control_to_32(&user_bytes(ctl, out[5].min(room64))?, room as usize, time32,
            |fd| { let _ = native(nr::CLOSE, [fd as u64, 0, 0, 0, 0, 0]); });
        if !all { mflags |= MSG_CTRUNC; }
        copy_to_user(h[4] as u64, &c)?;
        used = c.len() as u32;
    }
    if h[0] != 0 { write_user(msg as u64 + 4, out[1] as u32)?; }
    write_user(msg as u64 + 20, [used, mflags])?;
    Ok(r)
}

/// sendmmsg / recvmmsg: `struct mmsghdr` is a msghdr and the byte count, 32 bytes.
/// `one` does message `i`.
fn many(vec: u32, n: u32, mut one: impl FnMut(u32, u32) -> SysResult) -> SysResult {
    let mut done = 0;
    while done < n.min(1024) {
        let h = vec.checked_add(done * 32).ok_or(EFAULT)?;
        match one(done, h) {
            Ok(len) => write_user(h as u64 + 28, len as u32)?,
            Err(e) if done == 0 => return Err(e),
            Err(_) => break,
        }
        done += 1;
    }
    Ok(done as u64)
}

pub fn sendmmsg(fd: u32, vec: u32, n: u32, flags: u32) -> SysResult { many(vec, n, |_, h| sendmsg(fd, h, flags)) }

/// After the first message only what is already queued, as `net::sys_recvmmsg` does.
pub fn recvmmsg(fd: u32, vec: u32, n: u32, flags: u32, time32: bool) -> SysResult {
    const MSG_DONTWAIT: u32 = 0x40;
    const MSG_WAITFORONE: u32 = 0x10000;
    let flags = flags & !MSG_WAITFORONE;
    many(vec, n, |i, h| recvmsg(fd, h, if i > 0 { flags | MSG_DONTWAIT } else { flags }, time32))
}

// ---------------- programs, threads ----------------


pub fn execve(f: &mut SyscallFrame, path: u32, argv: u32, envp: u32) -> SysResult {
    let path = read_cstr(path as u64, 4096)?;
    // NULL-terminated arrays of 32-bit string pointers, within Linux's limits.
    let mut room = crate::syscall::ARG_MAX;
    let argv = crate::syscall::read_str_array(argv as u64, 4, &mut room)?;
    let envp = crate::syscall::read_str_array(envp as u64, 4, &mut room)?;
    process::execve(f, &path, argv, envp).map(|_| 0)
}

pub fn vfork(f: &SyscallFrame) -> SysResult {
    use process::clone_flags::{CLONE_VFORK, CLONE_VM};
    process::clone(f, &process::CloneArgs { flags: CLONE_VM | CLONE_VFORK, exit_signal: signal::SIGCHLD, ..Default::default() })
}

/// timer_create: `struct sigevent` starts with a pointer-sized value.
pub fn timer_create(clock: u32, event: u32, id: u32) -> SysResult {
    let mut s = Scratch::new()?;
    let event = match event {
        0 => 0,
        e => {
            let [value, signo, notify, tid]: [u32; 4] = read_user(e as u64)?;
            s.put([value, 0, signo, notify, tid, 0])?
        }
    };
    native(nr::TIMER_CREATE, [clock as u64, event, id as u64, 0, 0, 0])
}

/// set_robust_list: the list itself has 32-bit links (`futex::exit_robust_list`).
pub fn set_robust_list(head: u32, len: u32) -> SysResult {
    if len != 12 { return Err(EINVAL); }
    process::with_current(|p| p.robust_list = head as u64);
    Ok(0)
}

pub fn get_robust_list(tid: u32, head: u32, len: u32) -> SysResult {
    let tid = if tid == 0 { process::current_pid() } else { tid as u64 };
    let h = process::with_sched(|s| s.procs.get(&tid).filter(|p| p.is_user()).map(|p| p.robust_list)).ok_or(ESRCH)?;
    write_user(head as u64, h as u32)?;
    write_user(len as u64, 12u32)?;
    Ok(0)
}

// ---------------- signals ----------------

/// rt_sigaction: { handler, flags, restorer, u64 mask }.
pub fn rt_sigaction(sig: u32, act: u32, old: u32, size: u32) -> SysResult {
    if size != 8 { return Err(EINVAL); }
    let new = if act != 0 {
        let [handler, flags, restorer, m0, m1]: [u32; 5] = read_user(act as u64)?;
        Some(SigAction { handler: handler as u64, flags: flags as u64, restorer: restorer as u64, mask: m0 as u64 | (m1 as u64) << 32 })
    } else { None };
    let o = signal::set_action(sig as u64, new)?;
    if old != 0 { write_user(old as u64, [o.handler as u32, o.flags as u32, o.restorer as u32, o.mask as u32, (o.mask >> 32) as u32])?; }
    Ok(0)
}

/// sigaltstack, with a 32-bit stack_t.
pub fn sigaltstack(f: &SyscallFrame, new: u32, old: u32) -> SysResult {
    let n = if new == 0 { None } else {
        let [sp, flags, size] = read_user::<[u32; 3]>(new as u64)?;
        Some(crate::signal::AltStack { sp: sp as u64, flags, size: size as u64 })
    };
    let o = crate::signal::sigaltstack(n, f.user_rsp as u32 as u64)?;
    if old != 0 { write_user(old as u64, [o.sp as u32, o.flags, o.size as u32])?; }
    Ok(0)
}

// ---------------- seccomp ----------------

/// `struct sock_fprog` { u16 len; pointer } as the 64-bit one.
fn fprog(s: &mut Scratch, ptr: u32) -> Result<u64, i64> {
    let [len, prog]: [u32; 2] = read_user(ptr as u64)?;
    s.put([len as u64 & 0xffff, prog as u64])
}

pub fn seccomp(op: u32, flags: u32, arg: u32) -> SysResult {
    let mut s = Scratch::new()?;
    let arg = if op == 1 { fprog(&mut s, arg)? } else { arg as u64 };
    native(nr::SECCOMP, [op as u64, flags as u64, arg, 0, 0, 0])
}

pub fn prctl(a: &super::Args) -> SysResult {
    const PR_SET_SECCOMP: u32 = 22;
    let mut s = Scratch::new()?;
    let mut w = a.map(|v| v as u64);
    if a[0] == PR_SET_SECCOMP && a[1] == 2 { w[2] = fprog(&mut s, a[2])?; }
    native(nr::PRCTL, w)
}

#[test_case]
fn control_messages_round_trip() {
    // SCM_RIGHTS with three descriptors (24 bytes), then SCM_CREDENTIALS (24).
    let mut c = Vec::new();
    for w in [24u32, 1, 1, 7, 8, 9, 24, 1, 2, 100, 0, 0] { c.extend_from_slice(&w.to_le_bytes()); }
    let b = control_to_64(&c).unwrap();
    assert_eq!(b.len(), 32 + 32);
    assert_eq!((b[0], b[32]), (28, 28));
    assert_eq!(control_to_32(&b, 100, false, |_| panic!()), (c.clone(), true));
    assert_eq!(control_to_32(&b, 30, false, |_| panic!()), (c[..24].to_vec(), false));
    let mut closed = Vec::new();
    let (short, all) = control_to_32(&b, 16, false, |fd| closed.push(fd));
    assert_eq!((short.len(), short[0], all, closed), (16, 16, false, alloc::vec![8, 9]));
    assert!(control_to_64(&[200, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0]).is_err());
}
