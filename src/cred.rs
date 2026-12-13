//! Process credentials: real/effective/saved/filesystem user and group ids and the
//! supplementary groups, with Linux's rules for changing them (setuid(2) and friends:
//! a privileged process, euid 0, may set anything; others only swap between their real,
//! effective and saved ids). Inherited by fork and kept across execve.
//!
//! Identity only: file permissions, kill() and the rest are not checked against these
//! (everything may do everything, as before). It exists so programs that drop
//! privileges (Trinity's children, daemons, `su`) see the ids they set.

use crate::process;
use crate::syscall::errno::{EFAULT, EINVAL, ENOMEM, EPERM};
use crate::syscall::{read_user, write_user, SysResult};
use alloc::vec::Vec;

/// NGROUPS_MAX.
const NGROUPS_MAX: usize = 65536;

#[derive(Clone, Debug, Default)]
pub struct Cred {
    pub uid: u32, pub euid: u32, pub suid: u32, pub fsuid: u32,
    pub gid: u32, pub egid: u32, pub sgid: u32, pub fsgid: u32,
    pub groups: Vec<u32>,
}

impl Cred {
    pub const ROOT: Cred = Cred { uid: 0, euid: 0, suid: 0, fsuid: 0, gid: 0, egid: 0, sgid: 0, fsgid: 0, groups: Vec::new() };
    fn privileged(&self) -> bool { self.euid == 0 }
}

/// -1 as an id argument: leave it unchanged.
const KEEP: u32 = u32::MAX;

fn with_cred<R>(f: impl FnOnce(&mut Cred) -> R) -> R { process::with_current(|p| f(&mut p.cred)) }

pub fn current() -> Cred { process::with_current(|p| p.cred.clone()) }

/// May a process with credentials `from` send a signal to one with `to` (Linux's
/// kill_ok_by_cred)? Root may signal anyone; others need their real or effective uid to
/// be the target's real or saved uid. (SIGCONT within a session is the caller's check.)
pub fn may_signal(from: &Cred, to: &Cred) -> bool {
    from.euid == 0 || from.euid == to.suid || from.euid == to.uid || from.uid == to.suid || from.uid == to.uid
}

/// Which id a set*id call works on.
#[derive(Clone, Copy)]
pub enum Which { User, Group }

fn ids(c: &mut Cred, w: Which) -> (&mut u32, &mut u32, &mut u32, &mut u32) {
    match w {
        Which::User => (&mut c.uid, &mut c.euid, &mut c.suid, &mut c.fsuid),
        Which::Group => (&mut c.gid, &mut c.egid, &mut c.sgid, &mut c.fsgid),
    }
}

/// setuid/setgid: privileged sets all three; otherwise only the effective id, to the
/// real or saved one.
pub fn sys_setid(w: Which, id: u64) -> SysResult {
    let id = id as u32;
    if id == KEEP { return Err(EINVAL); }
    with_cred(|c| {
        let p = c.privileged();
        let (r, e, s, fs) = ids(c, w);
        if p { *r = id; *e = id; *s = id; }
        else if id == *r || id == *s { *e = id; }
        else { return Err(EPERM); }
        *fs = *e;
        Ok(0)
    })
}

/// setreuid/setregid. Unprivileged: the real id may become the effective one (or stay);
/// the effective id may become the real, effective or saved one. The saved id follows
/// the new effective id when the real id is set, or the effective id is set to anything
/// other than the old real id.
pub fn sys_setreid(w: Which, ruid: u64, euid: u64) -> SysResult {
    let (nr, ne) = (ruid as u32, euid as u32);
    with_cred(|c| {
        let p = c.privileged();
        let (r, e, s, fs) = ids(c, w);
        let (or, oe, os) = (*r, *e, *s);
        if nr != KEEP && !p && nr != or && nr != oe { return Err(EPERM); }
        if ne != KEEP && !p && ne != or && ne != oe && ne != os { return Err(EPERM); }
        if nr != KEEP { *r = nr; }
        if ne != KEEP { *e = ne; }
        if nr != KEEP || (ne != KEEP && ne != or) { *s = *e; }
        *fs = *e;
        Ok(0)
    })
}

/// setresuid/setresgid: unprivileged, each new id must be one of the current three.
pub fn sys_setresid(w: Which, a: u64, b: u64, cc: u64) -> SysResult {
    let new = [a as u32, b as u32, cc as u32];
    with_cred(|c| {
        let p = c.privileged();
        let (r, e, s, fs) = ids(c, w);
        let cur = [*r, *e, *s];
        if !p && new.iter().any(|&n| n != KEEP && !cur.contains(&n)) { return Err(EPERM); }
        if new[0] != KEEP { *r = new[0]; }
        if new[1] != KEEP { *e = new[1]; }
        if new[2] != KEEP { *s = new[2]; }
        *fs = *e;
        Ok(0)
    })
}

pub fn sys_getresid(w: Which, ra: u64, ea: u64, sa: u64) -> SysResult {
    let (r, e, s) = with_cred(|c| { let (r, e, s, _) = ids(c, w); (*r, *e, *s) });
    write_user(ra, r)?;
    write_user(ea, e)?;
    write_user(sa, s)?;
    Ok(0)
}

/// setfsuid/setfsgid: always returns the old value; changes it only to one of the real,
/// effective, saved or current fs ids (or anything, privileged).
pub fn sys_setfsid(w: Which, id: u64) -> SysResult {
    let id = id as u32;
    with_cred(|c| {
        let p = c.privileged();
        let (r, e, s, fs) = ids(c, w);
        let old = *fs;
        if id != KEEP && (p || [*r, *e, *s, *fs].contains(&id)) { *fs = id; }
        Ok(old as u64)
    })
}

pub fn sys_getgroups(size: u64, list: u64) -> SysResult {
    let g = with_cred(|c| c.groups.clone());
    let size = size as i32;
    if size < 0 { return Err(EINVAL); }
    if size == 0 { return Ok(g.len() as u64); }
    if (size as usize) < g.len() { return Err(EINVAL); }
    for (i, id) in g.iter().enumerate() { write_user(list + 4 * i as u64, *id)?; }
    Ok(g.len() as u64)
}

pub fn sys_setgroups(size: u64, list: u64) -> SysResult {
    let size = size as i32;
    if size < 0 || size as usize > NGROUPS_MAX { return Err(EINVAL); }
    if !with_cred(|c| c.privileged()) { return Err(EPERM); }
    if size > 0 && list == 0 { return Err(EFAULT); }
    let mut g = Vec::new();
    g.try_reserve_exact(size as usize).map_err(|_| ENOMEM)?;
    for i in 0..size as u64 { g.push(read_user::<u32>(list + 4 * i)?); }
    g.sort_unstable();
    with_cred(|c| c.groups = g);
    Ok(0)
}
