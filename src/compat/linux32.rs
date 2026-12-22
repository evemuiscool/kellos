//! Linux's i386 ABI: the system calls that need more than widened arguments, for
//! unmodified 32-bit Linux programs (src/abi/linux32.tbl lists all; `compat` ones are
//! here). Three generations live side by side in it: 16-bit ids and 32-bit offsets
//! (1991), the *32 and *64 calls that widened them, and the *_time64 calls (2019), which
//! take the 64-bit structures and so mostly need nothing from us.
use super::conv;
use super::{native, seg, signal as sig32, widen, Args, Entry, Scratch, COMPAT, NONE};
use crate::ipc::{sem, shm, Layout, IPC_INFO, IPC_SET, IPC_STAT};
use crate::process;
use crate::signal::{self, SigAction, UNBLOCKABLE};
use crate::syscall::errno::*;
use crate::syscall::{nr, read_user, user_bytes, write_user, copy_to_user, SysResult, SyscallFrame};
use alloc::vec::Vec;

include!(concat!(env!("OUT_DIR"), "/linux32_syscalls.rs"));

// ---------------- times ----------------

/// A 32-bit timespec or timeval (two longs) at `p` as a 64-bit one; null stays null.
fn time_in(s: &mut Scratch, p: u32) -> Result<u64, i64> { times_in::<2>(s, p) }

fn times_in<const N: usize>(s: &mut Scratch, p: u32) -> Result<u64, i64> {
    if p == 0 { return Ok(0); }
    s.put(read_user::<[i32; N]>(p as u64)?.map(|v| v as i64))
}

/// Copy `N` longs the kernel wrote at `from` to the 32-bit ones at `to`.
fn longs_out<const N: usize>(from: u64, to: u32) -> Result<(), i64> {
    write_user(to as u64, read_user::<[u64; N]>(from)?.map(|v| v as u32))
}

/// Run `call` with room for `N` longs, and hand them on to `to` unless that is null.
fn with_longs<const N: usize>(s: &mut Scratch, to: u32, call: impl FnOnce(u64) -> SysResult) -> SysResult {
    if to == 0 { return call(0); }
    let p = s.put([0u64; N])?;
    let r = call(p)?;
    longs_out::<N>(p, to)?;
    Ok(r)
}

// ---------------- 16-bit ids ----------------

/// A 16-bit id argument; -1 ("leave it") stays -1.
fn id(v: u32) -> u64 { if v as u16 == u16::MAX { u32::MAX as u64 } else { v as u16 as u64 } }
/// What a 16-bit call reports for an id that doesn't fit.
fn id_out(v: u32) -> u16 { u16::try_from(v).unwrap_or(65534) }

fn resid16(call: u64, a: &Args) -> SysResult {
    let mut s = Scratch::new()?;
    let p = s.put([0u32; 3])?;
    native(call, [p, p + 4, p + 8, 0, 0, 0])?;
    for (v, to) in read_user::<[u32; 3]>(p)?.into_iter().zip(a) { write_user(*to as u64, id_out(v))?; }
    Ok(0)
}

const MAX_GROUPS: u32 = 65536;

fn getgroups16(n: u32, list: u32) -> SysResult {
    if n as i32 <= 0 { return native(nr::GETGROUPS, [n as u64, 0, 0, 0, 0, 0]); }
    let mut s = Scratch::new()?;
    let p = s.alloc(4 * n.min(16384) as u64)?;
    let got = native(nr::GETGROUPS, [n.min(16384) as u64, p, 0, 0, 0, 0])?;
    for i in 0..got { write_user(list as u64 + 2 * i, id_out(read_user(p + 4 * i)?))?; }
    Ok(got)
}

fn setgroups16(n: u32, list: u32) -> SysResult {
    if n > MAX_GROUPS { return Err(EINVAL); }
    let b: Vec<u8> = user_bytes(list as u64, 2 * n as u64)?.chunks_exact(2)
        .flat_map(|g| (u16::from_le_bytes([g[0], g[1]]) as u32).to_le_bytes()).collect();
    let mut s = Scratch::new()?;
    let p = s.put_bytes(&b)?;
    native(nr::SETGROUPS, [n as u64, p, 0, 0, 0, 0])
}

// ---------------- files ----------------

#[derive(Clone, Copy)]
enum StatKind { Old, Stat64 }

/// A stat call: `call` writes the x86_64 structure, `kind` says which i386 one goes to `out`.
fn stat(kind: StatKind, out: u32, call: impl FnOnce(u64) -> SysResult) -> SysResult {
    let mut s = Scratch::new()?;
    let p = s.alloc(144)?;
    call(p)?;
    let b: [u8; 144] = read_user(p)?;
    let l = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let w = |o: usize| u32::from_le_bytes(b[o..o + 4].try_into().unwrap());
    let (dev, ino, nlink, mode, uid, gid, rdev, size, blksize, blocks) = (l(0), l(8), l(16), w(24), w(28), w(32), l(40), l(48), l(56), l(64));
    let times = [72, 80, 88, 96, 104, 112].map(|o| l(o) as u32);
    let mut v: Vec<u8> = Vec::with_capacity(96);
    let mut put = |b: &[u8]| v.extend_from_slice(b);
    match kind {
        StatKind::Old => {
            // Programs built without large file support must hear that it doesn't fit.
            if size > i32::MAX as u64 || ino > u32::MAX as u64 { return Err(EOVERFLOW); }
            put(&(dev as u32).to_le_bytes());
            put(&(ino as u32).to_le_bytes());
            for h in [mode as u16, nlink.min(0xffff) as u16, id_out(uid), id_out(gid)] { put(&h.to_le_bytes()); }
            for x in [rdev as u32, size as u32, blksize as u32, blocks as u32] { put(&x.to_le_bytes()); }
            for t in times { put(&t.to_le_bytes()); }
            put(&[0; 8]);
        }
        StatKind::Stat64 => {
            put(&dev.to_le_bytes());
            for x in [0, ino as u32, mode, nlink as u32, uid, gid] { put(&x.to_le_bytes()); }
            put(&rdev.to_le_bytes());
            put(&[0; 4]);
            put(&size.to_le_bytes());
            put(&(blksize as u32).to_le_bytes());
            put(&blocks.to_le_bytes());
            for t in times { put(&t.to_le_bytes()); }
            put(&ino.to_le_bytes());
        }
    }
    copy_to_user(out as u64, &v)?;
    Ok(0)
}

fn statfs(call: u64, what: u32, size64: Option<u32>, out: u32) -> SysResult {
    if size64.is_some_and(|n| n != 84 && n != 88) { return Err(EINVAL); }
    let mut s = Scratch::new()?;
    let p = s.put([0u64; 15])?;
    native(call, [what as u64, p, 0, 0, 0, 0])?;
    let v: [u64; 15] = read_user(p)?;
    let mut b: Vec<u8> = Vec::with_capacity(84);
    let mut w = |x: u64| b.extend_from_slice(&(x as u32).to_le_bytes());
    w(v[0]);
    w(v[1]);
    for &x in &v[2..7] {
        match size64 {
            Some(_) => { w(x); w(x >> 32); }
            None => w(x.min(u32::MAX as u64)),
        }
    }
    w(v[7]);
    w(v[7] >> 32);
    for x in [v[8], v[9], v[10], 0, 0, 0, 0] { w(x); }
    copy_to_user(out as u64, &b)?;
    Ok(0)
}

/// getdents, from getdents64's records, which are never shorter.
fn getdents(fd: u32, out: u32, len: u32) -> SysResult {
    let mut s = Scratch::new()?;
    let n = len.min(64 * 1024) as u64;
    let p = s.alloc(n)?;
    let got = native(nr::GETDENTS64, [fd as u64, p, n, 0, 0, 0])?;
    let b = user_bytes(p, got)?;
    let mut v = Vec::with_capacity(b.len());
    let mut at = 0;
    while at < b.len() {
        let l = |o: usize| u64::from_le_bytes(b[at + o..at + o + 8].try_into().unwrap());
        // The records were in user memory: another thread may have written there since
        // (64-bit code can reach the scratch area).
        if b.len() - at < 20 { return Err(EFAULT); }
        let reclen = u16::from_le_bytes([b[at + 16], b[at + 17]]) as usize;
        if reclen < 20 || reclen > b.len() - at { return Err(EFAULT); }
        let rec = &b[at..at + reclen];
        let name = &rec[19..19 + rec[19..].iter().position(|&c| c == 0).unwrap_or(reclen - 19)];
        let start = v.len();
        let size = (10 + name.len() + 2).next_multiple_of(4);
        v.extend_from_slice(&(l(0) as u32).to_le_bytes());
        v.extend_from_slice(&(l(8) as u32).to_le_bytes());
        v.extend_from_slice(&(size as u16).to_le_bytes());
        v.extend_from_slice(name);
        v.resize(start + size, 0);
        v[start + size - 1] = rec[18]; // the type, after the name's NUL
        at += reclen;
    }
    copy_to_user(out as u64, &v)?;
    Ok(v.len() as u64)
}

fn fcntl(fd: u32, cmd: u32, arg: u32) -> SysResult {
    // F_GETLK64, F_SETLK64, F_SETLKW64: the others with a wider struct flock (whose
    // first field is all the kernel looks at).
    let cmd = if (12..=14).contains(&cmd) { cmd - 7 } else { cmd };
    native(nr::FCNTL, [fd as u64, cmd as u64, arg as u64, 0, 0, 0])
}

/// select: descriptor sets are arrays of 32-bit words, and so may end halfway through a
/// 64-bit one. `t`: the timeout, converted already.
fn select(s: &mut Scratch, call: u64, n: u32, sets: [u32; 3], t: u64, mask: u32) -> SysResult {
    if n as i32 <= -1 { return Err(EINVAL); }
    let bytes = n.min(64 * 1024).div_ceil(32) as u64 * 4;
    let mut p = [0u64; 3];
    for (to, &from) in p.iter_mut().zip(&sets) {
        if from == 0 { continue; }
        let mut b = user_bytes(from as u64, bytes)?;
        b.resize(b.len().next_multiple_of(8), 0);
        *to = s.put_bytes(&b)?;
    }
    // pselect6: the signal mask's address and size, in 32 bits.
    let mask = match mask {
        0 => 0,
        m => { let [p, size]: [u32; 2] = read_user(m as u64)?; s.put_bytes(&[(p as u64).to_le_bytes(), (size as u64).to_le_bytes()].concat())? }
    };
    let r = native(call, [n as u64, p[0], p[1], p[2], t, mask])?;
    for (&from, &to) in p.iter().zip(&sets) { if to != 0 { copy_to_user(to as u64, &user_bytes(from, bytes)?)?; } }
    Ok(r)
}

// ---------------- sockets ----------------

const SOL_SOCKET: u32 = 1;
const SO_RCVTIMEO: u32 = 20;
const SO_SNDTIMEO: u32 = 21;
/// SO_RCVTIMEO_NEW, SO_SNDTIMEO_NEW: the same with the 64-bit timeval.
const TIMEO_NEW: u32 = 66 - SO_RCVTIMEO;

fn setsockopt(fd: u32, level: u32, opt: u32, val: u32, len: u32) -> SysResult {
    let call = |opt: u32, val: u64, len: u32| native(nr::SETSOCKOPT, [fd as u64, level as u64, opt as u64, val, len as u64, 0]);
    match opt {
        SO_RCVTIMEO | SO_SNDTIMEO if level == SOL_SOCKET => {
            if len < 8 { return Err(EINVAL); }
            let mut s = Scratch::new()?;
            let t = time_in(&mut s, val)?;
            call(opt, t, 16)
        }
        66 | 67 if level == SOL_SOCKET => call(opt - TIMEO_NEW, val as u64, len),
        _ => call(opt, val as u64, len),
    }
}

fn getsockopt(fd: u32, level: u32, opt: u32, val: u32, lenp: u32) -> SysResult {
    let call = |opt: u32, val: u64, lenp: u64| native(nr::GETSOCKOPT, [fd as u64, level as u64, opt as u64, val, lenp, 0]);
    match opt {
        SO_RCVTIMEO | SO_SNDTIMEO if level == SOL_SOCKET => {
            let room: i32 = read_user(lenp as u64)?;
            if room < 0 { return Err(EINVAL); }
            let mut s = Scratch::new()?;
            let (t, l) = (s.put([0u64; 2])?, s.put(16u32)?);
            call(opt, t, l)?;
            let b: Vec<u8> = read_user::<[u64; 2]>(t)?.iter().flat_map(|&v| (v as u32).to_le_bytes()).collect();
            let n = (room as usize).min(8);
            copy_to_user(val as u64, &b[..n])?;
            write_user(lenp as u64, n as u32)?;
            Ok(0)
        }
        66 | 67 if level == SOL_SOCKET => call(opt - TIMEO_NEW, val as u64, lenp as u64),
        _ => call(opt, val as u64, lenp as u64),
    }
}

/// socketcall: every socket call behind one number, its arguments in an array.
fn socketcall(which: u32, args: u32) -> SysResult {
    const NARGS: [u8; 21] = [0, 3, 3, 3, 2, 3, 3, 3, 4, 4, 4, 6, 6, 2, 5, 5, 3, 3, 4, 5, 4];
    const CALLS: [u64; 21] = [0, nr::SOCKET, nr::BIND, nr::CONNECT, nr::LISTEN, nr::ACCEPT, nr::GETSOCKNAME, nr::GETPEERNAME,
        nr::SOCKETPAIR, nr::SENDTO, nr::RECVFROM, nr::SENDTO, nr::RECVFROM, nr::SHUTDOWN, 0, 0, 0, 0, nr::ACCEPT4, 0, 0];
    let n = *NARGS.get(which as usize).filter(|&&n| n > 0).ok_or(EINVAL)? as usize;
    let b = user_bytes(args as u64, 4 * n as u64)?;
    let mut a: Args = [0; 6];
    for (a, b) in a.iter_mut().zip(b.chunks_exact(4)) { *a = u32::from_le_bytes(b.try_into().unwrap()); }
    match which {
        14 => setsockopt(a[0], a[1], a[2], a[3], a[4]),
        15 => getsockopt(a[0], a[1], a[2], a[3], a[4]),
        16 => conv::sendmsg(a[0], a[1], a[2]),
        17 => conv::recvmsg(a[0], a[1], a[2], true),
        19 => conv::recvmmsg(a[0], a[1], a[2], a[3], true),
        20 => conv::sendmmsg(a[0], a[1], a[2], a[3]),
        // send() and recv() leave the address arguments zero.
        _ => native(CALLS[which as usize], a.map(|v| v as u64)),
    }
}

// ---------------- signals ----------------

/// sigaction: { handler, u32 mask, flags, restorer }.
fn sigaction(sig: u32, act: u32, old: u32) -> SysResult {
    let new = if act != 0 {
        let [handler, mask, flags, restorer]: [u32; 4] = read_user(act as u64)?;
        Some(SigAction { handler: handler as u64, flags: flags as u64, restorer: restorer as u64, mask: mask as u64 })
    } else { None };
    let o = signal::set_action(sig as u64, new)?;
    if old != 0 { write_user(old as u64, [o.handler as u32, o.mask as u32, o.flags as u32, o.restorer as u32])?; }
    Ok(0)
}

/// The low half of the blocked set, changed by `f`; returns it as it was.
fn mask32(f: impl FnOnce(u32) -> Option<u32>) -> u32 {
    process::with_current(|p| {
        let old = p.sig.blocked;
        if let Some(n) = f(old as u32) { p.sig.blocked = (old & !0xffff_ffff | n as u64) & !UNBLOCKABLE; }
        old as u32
    })
}

fn sigprocmask(how: u32, set: u32, old: u32) -> SysResult {
    let new = if set != 0 { Some(read_user::<u32>(set as u64)?) } else { None };
    if new.is_some() && how > 2 { return Err(EINVAL); }
    let was = mask32(|cur| new.map(|n| match how { 0 => cur | n, 1 => cur & !n, _ => n }));
    if old != 0 { write_user(old as u64, was)?; }
    Ok(0)
}

// ---------------- processes ----------------

fn wait4(pid: u32, status: u32, options: u32, rusage: u32) -> SysResult {
    let mut s = Scratch::new()?;
    with_longs::<18>(&mut s, rusage, |p| native(nr::WAIT4, [pid as i32 as i64 as u64, status as u64, options as u64, p, 0, 0]))
}

/// clone(flags, stack, parent_tid, tls, child_tid): the last two are the other way round
/// on x86_64, and tls is a `struct user_desc *`.
fn clone(f: &SyscallFrame, a: &Args) -> SysResult {
    let [flags, stack, parent_tid, tls, child_tid, _] = *a;
    if flags & 0xff > 64 { return Err(EINVAL); }
    clone_with(f, process::CloneArgs {
        flags: (flags & !0xff) as u64, exit_signal: flags as u8, stack: stack as u64,
        parent_tid: parent_tid as u64, child_tid: child_tid as u64, tls: tls as u64, tls_desc: None,
    })
}

fn clone_with(f: &SyscallFrame, mut c: process::CloneArgs) -> SysResult {
    if c.flags & process::clone_flags::CLONE_SETTLS != 0 { c.tls_desc = Some(seg::clone_tls(c.tls)?); }
    process::clone(f, &c)
}

fn getrlimit(resource: u32, out: u32, infinity: u32) -> SysResult {
    let mut s = Scratch::new()?;
    let p = s.put([0u64; 2])?;
    native(nr::GETRLIMIT, [resource as u64, p, 0, 0, 0, 0])?;
    write_user(out as u64, read_user::<[u64; 2]>(p)?.map(|v| v.min(infinity as u64) as u32))?;
    Ok(0)
}

fn sysinfo(out: u32) -> SysResult {
    let mut s = Scratch::new()?;
    let p = s.alloc(112)?;
    native(nr::SYSINFO, [p, 0, 0, 0, 0, 0])?;
    let v: [u64; 14] = read_user(p)?;
    // Count in larger units until all the sizes fit.
    let (mut unit, mut shift) = (v[13] as u32 as u64, 0);
    while (v[4..10].iter().any(|&x| x >> shift > u32::MAX as u64)) && unit < 1 << 20 { shift += 1; unit <<= 1; }
    let mut o = [0u32; 16];
    for i in 0..4 { o[i] = v[i] as u32; } // uptime, loads
    for i in 4..10 { o[i] = (v[i] >> shift) as u32; } // total, free, shared, buffer, total and free swap
    o[10] = v[10] as u32; // procs
    o[13] = unit as u32;
    write_user(out as u64, o)?;
    Ok(0)
}

// ---------------- System V IPC ----------------

/// ipc: every System V IPC call behind one number (libraries that must run on kernels
/// before 5.1 use it). Message queues are missing, for 64-bit programs too.
fn sysv_ipc(s: &mut Scratch, a: &Args) -> SysResult {
    const SEMOP: u32 = 1; const SEMGET: u32 = 2; const SEMCTL: u32 = 3; const SEMTIMEDOP: u32 = 4;
    const SHMAT: u32 = 21; const SHMDT: u32 = 22; const SHMGET: u32 = 23; const SHMCTL: u32 = 24;
    let [call, first, second, third, ptr, fifth] = *a;
    let w = widen(b"uuuuuu", a);
    match call & 0xffff {
        SEMOP => sem::sys_semtimedop(w[1], w[4], w[2], 0),
        SEMTIMEDOP => { let t = time_in(s, fifth)?; sem::sys_semtimedop(w[1], w[4], w[2], t) }
        SEMGET => sem::sys_semget(w[1], w[2], w[3]),
        SEMCTL => {
            if ptr == 0 { return Err(EINVAL); }
            let arg: u32 = read_user(w[4])?;
            let cmd = ipc64(third, &[IPC_SET, IPC_STAT, sem::SEM_STAT, sem::SEM_STAT_ANY])?;
            sem::sys_semctl(w[1], w[2], cmd, arg as u64, Layout::Narrow)
        }
        SHMAT => {
            if call >> 16 == 1 { return Err(EINVAL); } // iBCS2's way of returning the address
            let at = shmat(first, ptr, second)?;
            write_user(w[3], at as u32)?;
            Ok(0)
        }
        SHMDT => shm::sys_shmdt(w[4]),
        SHMGET => shm::sys_shmget(w[1], w[2], w[3]),
        SHMCTL => {
            let cmd = ipc64(second, &[IPC_SET, IPC_STAT, IPC_INFO, shm::SHM_STAT, shm::SHM_STAT_ANY])?;
            shm::sys_shmctl(w[1], cmd, w[4], Layout::Narrow)
        }
        _ => Err(ENOSYS),
    }
}

/// A *ctl command without its IPC_64 flag, which commands with a structure (`structs`)
/// must have: without it they mean the structures of before Linux 2.4.
fn ipc64(cmd: u32, structs: &[u32]) -> SysResult {
    const IPC_64: u32 = 0x100;
    if cmd & IPC_64 == 0 && structs.contains(&cmd) { return Err(EINVAL); }
    Ok((cmd & !IPC_64) as u64)
}

fn shmat(id: u32, addr: u32, flags: u32) -> SysResult { shm::attach(id as i32, addr as u64, flags, !super::current_is_32bit()) }

// ---------------- the calls ----------------

/// i386 call `n`, one of the table's `compat` ones.
pub fn syscall(f: &mut SyscallFrame, n: u64, a: &Args) -> SysResult {
    let [a0, a1, a2, a3, a4, _] = *a;
    let w = widen(b"uuuuuu", a);
    let ids16 = |call: u64| native(call, a.map(id));
    let get16 = |call: u64| native(call, [0; 6]).map(|v| id_out(v as u32) as u64);
    let mut scratch = Scratch::new()?;
    let s = &mut scratch;
    match n {
        // processes
        2 => process::fork(f),
        190 => conv::vfork(f),
        120 => clone(f, a),
        435 => {
            let c = crate::syscall::read_clone3(w[0], w[1])?;
            clone_with(f, c)
        }
        11 => conv::execve(f, a0, a1, a2),
        7 => wait4(a0, a1, a2, 0),
        114 => wait4(a0, a1, a2, a3),
        284 => crate::syscall::sys_waitid(w[0], w[1], w[2], w[3], w[4], true, true),
        34 => Ok(0), // nice: accepted, like setpriority
        76 => getrlimit(a0, a1, i32::MAX as u32),
        191 => getrlimit(a0, a1, u32::MAX),
        77 => with_longs::<18>(s, a1, |p| native(nr::GETRUSAGE, [a0 as i32 as i64 as u64, p, 0, 0, 0, 0])),
        116 => sysinfo(a0),
        172 => conv::prctl(a),
        354 => conv::seccomp(a0, a1, a2),
        243 => seg::sys_set_thread_area(w[0]),
        244 => seg::sys_get_thread_area(w[0]),
        311 => conv::set_robust_list(a0, a1),
        312 => conv::get_robust_list(a0, a1, a2),
        240 => {
            // The fourth argument is a time for the waiting operations, else a count.
            let t = if matches!(a1 & 127, 0 | 6 | 9 | 11 | 13) { time_in(s, a3)? } else { w[3] };
            native(nr::FUTEX, [w[0], w[1], w[2], t, w[4], w[5]])
        }

        // ids
        23 => ids16(nr::SETUID), 46 => ids16(nr::SETGID),
        70 => ids16(nr::SETREUID), 71 => ids16(nr::SETREGID),
        164 => ids16(nr::SETRESUID), 170 => ids16(nr::SETRESGID),
        138 => ids16(nr::SETFSUID), 139 => ids16(nr::SETFSGID),
        165 => resid16(nr::GETRESUID, a), 171 => resid16(nr::GETRESGID, a),
        24 => get16(nr::GETUID), 47 => get16(nr::GETGID), 49 => get16(nr::GETEUID), 50 => get16(nr::GETEGID),
        80 => getgroups16(a0, a1), 81 => setgroups16(a0, a1),
        16 => native(nr::LCHOWN, [w[0], id(a1), id(a2), 0, 0, 0]),
        95 => native(nr::FCHOWN, [w[0], id(a1), id(a2), 0, 0, 0]),
        182 => native(nr::CHOWN, [w[0], id(a1), id(a2), 0, 0, 0]),

        // signals
        48 => {
            // signal(): System V semantics, SA_RESETHAND | SA_NODEFER.
            let new = SigAction { handler: w[1], flags: 0xc000_0000, restorer: 0, mask: 0 };
            signal::set_action(w[0], Some(new)).map(|o| o.handler)
        }
        67 => sigaction(a0, a1, a2),
        174 => conv::rt_sigaction(a0, a1, a2, a3),
        68 => Ok(mask32(|_| None) as u64),
        69 => Ok(mask32(|_| Some(a0)) as u64),
        126 => sigprocmask(a0, a1, a2),
        72 => {
            let high = process::with_current(|p| p.sig.blocked) & !0xffff_ffff;
            signal::sys_sigsuspend(Some(high | a2 as u64))
        }
        73 => {
            let p = s.put(0u64)?;
            signal::sys_rt_sigpending(p, 8)?;
            write_user(w[0], read_user::<u32>(p)?)?;
            Ok(0)
        }
        119 => Ok(sig32::sigreturn(f)),
        173 => Ok(sig32::rt_sigreturn(f)),
        186 => conv::sigaltstack(f, a0, a1),

        // times
        13 => {
            let t = native(nr::TIME, [0; 6])? as u32;
            if a0 != 0 { write_user(w[0], t)?; }
            Ok(t as u64)
        }
        43 => with_longs::<4>(s, a0, |p| native(nr::TIMES, [p, 0, 0, 0, 0, 0])).map(|t| t as u32 as u64),
        78 => {
            with_longs::<2>(s, a0, |p| native(nr::GETTIMEOFDAY, [p, 0, 0, 0, 0, 0]))?;
            if a1 != 0 { write_user(w[1], [0u32; 2])?; } // struct timezone: UTC
            Ok(0)
        }
        104 => {
            let new = times_in::<4>(s, a1)?;
            with_longs::<4>(s, a2, |old| native(nr::SETITIMER, [w[0], new, old, 0, 0, 0]))
        }
        177 => { let t = time_in(s, a2)?; native(nr::RT_SIGTIMEDWAIT, [w[0], w[1], t, w[3], 0, 0]) }
        259 => conv::timer_create(a0, a1, a2),
        260 => {
            let new = times_in::<4>(s, a2)?;
            with_longs::<4>(s, a3, |old| native(nr::TIMER_SETTIME, [w[0], w[1], new, old, 0, 0]))
        }
        261 => with_longs::<4>(s, a1, |p| native(nr::TIMER_GETTIME, [w[0], p, 0, 0, 0, 0])),
        105 => with_longs::<4>(s, a1, |p| native(nr::GETITIMER, [w[0], p, 0, 0, 0, 0])),
        162 => { let t = time_in(s, a0)?; native(nr::NANOSLEEP, [t, 0, 0, 0, 0, 0]) }
        265 => with_longs::<2>(s, a1, |p| native(nr::CLOCK_GETTIME, [w[0], p, 0, 0, 0, 0])),
        266 => with_longs::<2>(s, a1, |p| native(nr::CLOCK_GETRES, [w[0], p, 0, 0, 0, 0])),
        267 => { let t = time_in(s, a2)?; native(nr::CLOCK_NANOSLEEP, [w[0], w[1], t, 0, 0, 0]) }
        325 => {
            let new = times_in::<4>(s, a2)?;
            with_longs::<4>(s, a3, |old| native(nr::TIMERFD_SETTIME, [w[0], w[1], new, old, 0, 0]))
        }
        326 => with_longs::<4>(s, a1, |p| native(nr::TIMERFD_GETTIME, [w[0], p, 0, 0, 0, 0])),
        30 => { let t = times_in::<2>(s, a1)?; native(nr::UTIME, [w[0], t, 0, 0, 0, 0]) }
        271 => { let t = times_in::<4>(s, a1)?; native(nr::UTIMES, [w[0], t, 0, 0, 0, 0]) }
        299 => { let t = times_in::<4>(s, a2)?; native(nr::FUTIMESAT, [w[0], w[1], t, 0, 0, 0]) }
        320 => { let t = times_in::<4>(s, a2)?; native(nr::UTIMENSAT, [w[0], w[1], t, w[3], 0, 0]) }

        // System V IPC
        117 => sysv_ipc(s, a),
        394 => sem::sys_semctl(w[0], w[1], w[2], w[3], Layout::Narrow),
        396 => shm::sys_shmctl(w[0], w[1], w[2], Layout::Narrow),
        397 => shmat(a0, a1, a2),

        // files
        19 => {
            let r = native(nr::LSEEK, [w[0], a1 as i32 as i64 as u64, w[2], 0, 0, 0])?;
            if r > i32::MAX as u64 { Err(EOVERFLOW) } else { Ok(r) }
        }
        140 => {
            let r = native(nr::LSEEK, [w[0], w[1] << 32 | w[2], w[4], 0, 0, 0])?;
            write_user(w[3], r)?;
            Ok(0)
        }
        22 => native(nr::UMOUNT2, [w[0], 0, 0, 0, 0, 0]),
        54 => super::ioctl::ioctl(a0, a1, a2),
        55 | 221 => fcntl(a0, a1, a2),
        106 => stat(StatKind::Old, a1, |p| native(nr::STAT, [w[0], p, 0, 0, 0, 0])),
        107 => stat(StatKind::Old, a1, |p| native(nr::LSTAT, [w[0], p, 0, 0, 0, 0])),
        108 => stat(StatKind::Old, a1, |p| native(nr::FSTAT, [w[0], p, 0, 0, 0, 0])),
        195 => stat(StatKind::Stat64, a1, |p| native(nr::STAT, [w[0], p, 0, 0, 0, 0])),
        196 => stat(StatKind::Stat64, a1, |p| native(nr::LSTAT, [w[0], p, 0, 0, 0, 0])),
        197 => stat(StatKind::Stat64, a1, |p| native(nr::FSTAT, [w[0], p, 0, 0, 0, 0])),
        300 => stat(StatKind::Stat64, a2, |p| native(nr::NEWFSTATAT, [w[0], w[1], p, w[3], 0, 0])),
        99 => statfs(nr::STATFS, a0, None, a1),
        100 => statfs(nr::FSTATFS, a0, None, a1),
        268 => statfs(nr::STATFS, a0, Some(a1), a2),
        269 => statfs(nr::FSTATFS, a0, Some(a1), a2),
        141 => getdents(a0, a1, a2),
        145 => conv::vectored(nr::READV, a0, a1, a2, 0),
        146 => conv::vectored(nr::WRITEV, a0, a1, a2, 0),
        333 => conv::vectored(nr::PREADV, a0, a1, a2, w[3] | w[4] << 32),
        334 => conv::vectored(nr::PWRITEV, a0, a1, a2, w[3] | w[4] << 32),
        187 => {
            if a2 == 0 { return native(nr::SENDFILE, [w[0], w[1], 0, w[3], 0, 0]); }
            let off = s.put(read_user::<i32>(w[2])? as i64)?;
            let r = native(nr::SENDFILE, [w[0], w[1], off, w[3], 0, 0])?;
            write_user(w[2], read_user::<u64>(off)? as u32)?;
            Ok(r)
        }
        82 => {
            let [n, r, w, e, t]: [u32; 5] = read_user(w[0])?;
            let t = time_in(s, t)?;
            select(s, nr::SELECT, n, [r, w, e], t, 0)
        }
        142 => { let t = time_in(s, a4)?; select(s, nr::SELECT, a0, [a1, a2, a3], t, 0) }
        308 => { let t = time_in(s, a4)?; select(s, nr::PSELECT6, a0, [a1, a2, a3], t, w[5] as u32) }
        309 => { let t = time_in(s, a2)?; native(nr::PPOLL, [w[0], w[1], t, w[3], w[4], 0]) }
        90 => {
            let m: [u32; 6] = read_user(w[0])?;
            let mut m = m.map(|v| v as u64);
            if !super::current_is_32bit() { m[3] |= crate::mm::syscalls::MAP_32BIT; }
            native(nr::MMAP, m)
        }

        // sockets
        102 => socketcall(a0, a1),
        365 => getsockopt(a0, a1, a2, a3, a4),
        366 => setsockopt(a0, a1, a2, a3, a4),
        370 => conv::sendmsg(a0, a1, a2),
        372 => conv::recvmsg(a0, a1, a2, true),
        345 => conv::sendmmsg(a0, a1, a2, a3),
        337 | 417 => conv::recvmmsg(a0, a1, a2, a3, true),
        _ => Err(ENOSYS),
    }
}

#[test_case]
fn table_matches_the_abi() {
    // The numbers programs have had since 1991, 2001 and 2019.
    assert_eq!((TABLE[1].handler as u64, TABLE[3].handler as u64, TABLE[4].handler as u64), (nr::EXIT, nr::READ, nr::WRITE));
    assert_eq!((TABLE[192].handler as u64, TABLE[192].sig), (nr::MMAP, *b"uuuuip"));
    assert_eq!(TABLE[180].sig, *b"uuuluu");
    assert_eq!(TABLE[403].handler as u64, nr::CLOCK_GETTIME);
    assert_eq!((TABLE[0].handler, TABLE[17].handler), (219, NONE)); // restart_syscall; break, never implemented
}

#[test_case]
fn every_compat_call_is_here() {
    // As text: calling them would do things. The arms are the numbers before "=>" or "|".
    let src = include_str!("linux32.rs");
    let body = &src[src.find("pub fn syscall(").unwrap()..src.find("#[test_case]").unwrap()];
    let mut arms: Vec<usize> = Vec::new();
    for part in body.split("=>") {
        for w in part.rsplit(|c: char| c == ',' || c == '}' || c == '{' || c == '\n').next().unwrap_or("").split('|') {
            if let Ok(n) = w.trim().parse() { arms.push(n); }
        }
    }
    for (n, e) in TABLE.iter().enumerate() {
        assert_eq!(e.handler == COMPAT, arms.contains(&n), "i386 call {}", n);
    }
}
