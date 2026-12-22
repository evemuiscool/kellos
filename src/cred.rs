//! Process credentials: real/effective/saved/filesystem user and group ids and the
//! supplementary groups, with Linux's rules for changing them (setuid(2) and friends:
//! a privileged process, euid 0, may set anything; others only swap between their real,
//! effective and saved ids). Inherited by fork and kept across execve.
//!
//! kill() checks them (`may_signal`), and the VFS checks file access against the
//! filesystem ids, the groups and the effective capabilities (`vfs::permission`).
//!
//! Capabilities follow Linux's rules for a system without file capabilities: changing
//! uids away from 0 drops them (unless PR_SET_KEEPCAPS), changing the effective uid back
//! to 0 brings the permitted ones back into effect, and execve gives a root process
//! (real or effective uid 0) the full set and everyone else none (`exec_creds`).

use crate::process::{self, Process, CAP_FULL};
use crate::syscall::errno::{EFAULT, EINVAL, ENOMEM, EPERM};
use crate::syscall::{read_user, write_user, SysResult};
use crate::userns;
use alloc::vec::Vec;

/// NGROUPS_MAX.
const NGROUPS_MAX: usize = 65536;

#[derive(Clone, Debug, Default)]
pub struct Cred {
    pub uid: u32, pub euid: u32, pub suid: u32, pub fsuid: u32,
    pub gid: u32, pub egid: u32, pub sgid: u32, pub fsgid: u32,
    /// Supplementary groups, sorted.
    pub groups: Vec<u32>,
    /// prctl(PR_SET_KEEPCAPS): keep the permitted capabilities when every uid leaves 0.
    /// Cleared by execve.
    pub keepcaps: bool,
    /// The user namespace. All the ids here are kernel ids, whatever it is.
    pub ns: userns::Ns,
}

impl Cred {
    pub const ROOT: Cred = Cred { uid: 0, euid: 0, suid: 0, fsuid: 0, gid: 0, egid: 0, sgid: 0, fsgid: 0, groups: Vec::new(), keepcaps: false, ns: None };

    /// Is `gid` the filesystem group id or one of the supplementary groups (Linux's
    /// in_group_p)?
    pub fn in_group(&self, gid: u32) -> bool { self.fsgid == gid || self.groups.binary_search(&gid).is_ok() }

    /// The ids the process acts with: changing one resets PR_SET_PDEATHSIG.
    pub fn acting(&self) -> [u32; 4] { [self.euid, self.egid, self.fsuid, self.fsgid] }

    /// Is kernel uid `uid` root in this user namespace?
    pub fn is_root(&self, uid: u32) -> bool { userns::to_kernel(&self.ns, Which::User, 0) == Some(uid) }

    /// Do a file's owner and group have names in this user namespace? Capabilities only
    /// apply to files for which they do (Linux's capable_wrt_inode_uidgid).
    pub fn maps(&self, uid: u32, gid: u32) -> bool {
        self.ns.is_none() || userns::from_kernel(&self.ns, Which::User, uid).is_some() && userns::from_kernel(&self.ns, Which::Group, gid).is_some()
    }
}

// Capability numbers (linux/capability.h).
pub const CAP_CHOWN: u32 = 0;
pub const CAP_DAC_OVERRIDE: u32 = 1;
pub const CAP_DAC_READ_SEARCH: u32 = 2;
pub const CAP_FOWNER: u32 = 3;
pub const CAP_FSETID: u32 = 4;
pub const CAP_SETGID: u32 = 6;
pub const CAP_SETUID: u32 = 7;
pub const CAP_LINUX_IMMUTABLE: u32 = 9;
pub const CAP_NET_BIND_SERVICE: u32 = 10;
pub const CAP_NET_ADMIN: u32 = 12;
pub const CAP_NET_RAW: u32 = 13;
pub const CAP_IPC_LOCK: u32 = 14;
pub const CAP_IPC_OWNER: u32 = 15;
pub const CAP_SYS_CHROOT: u32 = 18;
pub const CAP_SYS_ADMIN: u32 = 21;
pub const CAP_MKNOD: u32 = 27;
pub const CAP_MAC_OVERRIDE: u32 = 32;

/// The capabilities that go with the filesystem uid being 0 (Linux's CAP_FS_MASK).
pub const CAP_FS_MASK: u64 = 1 << CAP_CHOWN | 1 << CAP_DAC_OVERRIDE | 1 << CAP_DAC_READ_SEARCH | 1 << CAP_FOWNER
    | 1 << CAP_FSETID | 1 << CAP_LINUX_IMMUTABLE | 1 << CAP_MKNOD | 1 << CAP_MAC_OVERRIDE;

/// Has the current task capability `cap` over the whole system: in its effective set, and
/// in the initial user namespace? (The kernel during early boot, before there are tasks,
/// has all of them.) For what a user namespace owns, see `userns::capable`.
pub fn capable(cap: u32) -> bool { with_current_cred(|_, caps| caps & 1 << cap != 0) }

/// The current task's credentials and effective capabilities over the whole system (none
/// in a user namespace), by reference (no copy of the groups), for permission checks.
/// Root with every capability before tasks exist.
pub fn with_current_cred<R>(f: impl FnOnce(&Cred, u64) -> R) -> R {
    with_cred_caps(|c| c.ns.is_none(), f)
}

/// `with_current_cred` for access to a file owned by `uid` and `gid`: with the
/// capabilities the task has over that file.
pub fn with_file_cred<R>(uid: u32, gid: u32, f: impl FnOnce(&Cred, u64) -> R) -> R {
    with_cred_caps(|c| c.maps(uid, gid), f)
}

fn with_cred_caps<R>(apply: impl Fn(&Cred) -> bool, f: impl FnOnce(&Cred, u64) -> R) -> R {
    let mut f = Some(f);
    match process::try_with_current(|p| (f.take().unwrap())(&p.cred, if apply(&p.cred) { p.caps[0] } else { 0 })) {
        Some(r) => r,
        None => (f.take().unwrap())(&Cred::ROOT, CAP_FULL),
    }
}

/// Linux's cap_emulate_setxuid, after a setuid-family call changed `p`'s uids from
/// (`ou`, `oe`, `os`): leaving uid 0 entirely drops the capabilities (unless keepcaps),
/// leaving effective uid 0 drops the effective ones, coming back raises them again.
fn fix_caps_setuid(p: &mut Process, (ou, oe, os): (u32, u32, u32)) {
    let c = &p.cred;
    let root = |id| c.is_root(id);
    if (root(ou) || root(oe) || root(os)) && !root(c.uid) && !root(c.euid) && !root(c.suid) && !c.keepcaps {
        p.caps[0] = 0;
        p.caps[1] = 0;
    }
    if root(oe) && !root(c.euid) { p.caps[0] = 0; }
    if !root(oe) && root(c.euid) { p.caps[0] = p.caps[1]; }
}

/// setfsuid: the filesystem capabilities follow the filesystem uid in and out of 0.
fn fix_caps_setfsuid(p: &mut Process, old: u32) {
    let (was, is) = (p.cred.is_root(old), p.cred.is_root(p.cred.fsuid));
    if was && !is { p.caps[0] &= !CAP_FS_MASK; }
    if !was && is { p.caps[0] |= p.caps[1] & CAP_FS_MASK; }
}

/// What execve of a file with `mode`, `uid` and `gid` makes of the current credentials:
/// (new credentials, new [effective, permitted, inheritable], AT_SECURE). Set-user-ID
/// and set-group-ID bits are honoured unless the mount is nosuid or the process has
/// promised no_new_privs. Nothing is changed: execve installs them at its point of no
/// return.
pub fn exec_creds(mode: u32, uid: u32, gid: u32, nosuid: bool) -> (Cred, [u64; 3], bool) {
    process::with_current(|p| {
        let old = &p.cred;
        let mut c = old.clone();
        c.keepcaps = false;
        // Set-user-ID to someone who doesn't exist in the user namespace: no change.
        if !nosuid && !p.no_new_privs && c.maps(uid, gid) {
            if mode & crate::vfs::S_ISUID != 0 { c.euid = uid; }
            if mode & crate::vfs::S_ISGID != 0 && mode & 0o010 != 0 { c.egid = gid; }
        }
        c.suid = c.euid; c.fsuid = c.euid;
        c.sgid = c.egid; c.fsgid = c.egid;
        // No file capabilities: root gets everything (bounding set | inheritable), others
        // nothing; the effective set is the permitted one if the effective uid is 0.
        let perm = if c.is_root(c.euid) || c.is_root(c.uid) { CAP_FULL | p.caps[2] } else { 0 };
        let eff = if c.is_root(c.euid) { perm } else { 0 };
        let secure = c.euid != c.uid || c.egid != c.gid || perm & !p.caps[1] != 0;
        (c, [eff, perm, p.caps[2]], secure)
    })
}

/// prctl options about credentials: PR_GET_KEEPCAPS / PR_SET_KEEPCAPS, and
/// PR_SET_PDEATHSIG / PR_GET_PDEATHSIG, which a change of credentials resets.
pub fn prctl(option: u64, a: [u64; 4]) -> Option<SysResult> {
    const PR_SET_PDEATHSIG: u32 = 1;
    const PR_GET_PDEATHSIG: u32 = 2;
    const PR_GET_KEEPCAPS: u32 = 7;
    const PR_SET_KEEPCAPS: u32 = 8;
    Some(match option as u32 {
        PR_SET_PDEATHSIG if a[0] <= 64 => { process::with_current(|p| p.pdeath_sig = a[0] as u8); Ok(0) }
        PR_SET_PDEATHSIG => Err(EINVAL),
        PR_GET_PDEATHSIG => crate::syscall::write_user(a[0], process::with_current(|p| p.pdeath_sig) as u32).map(|_| 0),
        PR_GET_KEEPCAPS => Ok(with_cred(|c| c.keepcaps) as u64),
        PR_SET_KEEPCAPS if a[0] <= 1 => { with_cred(|c| c.keepcaps = a[0] == 1); Ok(0) }
        PR_SET_KEEPCAPS => Err(EINVAL),
        _ => return None,
    })
}

/// -1 as an id argument: leave it unchanged.
const KEEP: u32 = u32::MAX;

/// An id argument that may be KEEP, as a kernel id.
fn id_or_keep(w: Which, id: u64) -> Result<u32, i64> { if id as u32 == KEEP { Ok(KEEP) } else { userns::arg(w, id as u32) } }

fn with_cred<R>(f: impl FnOnce(&mut Cred) -> R) -> R { process::with_current(|p| f(&mut p.cred)) }

/// May the current process set any id of kind `w` (CAP_SETUID / CAP_SETGID)?
fn privileged(p: &Process, w: Which) -> bool {
    p.caps[0] & 1 << match w { Which::User => CAP_SETUID, Which::Group => CAP_SETGID } != 0
}

/// Run a setuid-family change `f` on the current process, then fix up its capabilities
/// if user ids changed.
fn set_ids(w: Which, f: impl FnOnce(&mut Cred, bool) -> SysResult) -> SysResult {
    process::with_current(|p| {
        let pr = privileged(p, w);
        let old = (p.cred.uid, p.cred.euid, p.cred.suid);
        let act = p.cred.acting();
        let r = f(&mut p.cred, pr)?;
        if p.cred.acting() != act { p.pdeath_sig = 0; }
        if matches!(w, Which::User) { fix_caps_setuid(p, old); }
        Ok(r)
    })
}

pub fn current() -> Cred { process::with_current(|p| p.cred.clone()) }

/// May a process with credentials `from` send a signal to one with `to` (Linux's
/// kill_ok_by_cred)? Root may signal anyone; others need their real or effective uid to
/// be the target's real or saved uid. (SIGCONT within a session is the caller's check.)
pub fn may_signal(from: &Cred, to: &Cred) -> bool {
    from.euid == 0 || from.euid == to.suid || from.euid == to.uid || from.uid == to.suid || from.uid == to.uid
}

/// Which id a set*id call works on.
#[derive(Clone, Copy, PartialEq)]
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
    let id = userns::arg(w, id as u32)?;
    set_ids(w, |c, p| {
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
    let (nr, ne) = (id_or_keep(w, ruid)?, id_or_keep(w, euid)?);
    set_ids(w, |c, p| {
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
    let new = [id_or_keep(w, a)?, id_or_keep(w, b)?, id_or_keep(w, cc)?];
    set_ids(w, |c, p| {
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
    let ns = userns::current();
    let [r, e, s] = [r, e, s].map(|id| userns::shown(&ns, w, id));
    write_user(ra, r)?;
    write_user(ea, e)?;
    write_user(sa, s)?;
    Ok(0)
}

/// setfsuid/setfsgid: always returns the old value; changes it only to one of the real,
/// effective, saved or current fs ids (or anything, privileged).
pub fn sys_setfsid(w: Which, id: u64) -> SysResult {
    let ns = userns::current();
    // An id that isn't mapped changes nothing, like -1.
    let id = userns::to_kernel(&ns, w, id as u32).unwrap_or(KEEP);
    process::with_current(|pr| {
        let p = privileged(pr, w);
        let (r, e, s, fs) = ids(&mut pr.cred, w);
        let old = *fs;
        if id != KEEP && (p || [*r, *e, *s, *fs].contains(&id)) { *fs = id; }
        if *fs != old { pr.pdeath_sig = 0; }
        if matches!(w, Which::User) { fix_caps_setfsuid(pr, old); }
        Ok(userns::shown(&ns, w, old) as u64)
    })
}

pub fn sys_getgroups(size: u64, list: u64) -> SysResult {
    let g = with_cred(|c| c.groups.clone());
    let size = size as i32;
    if size < 0 { return Err(EINVAL); }
    if size == 0 { return Ok(g.len() as u64); }
    if (size as usize) < g.len() { return Err(EINVAL); }
    for (i, id) in g.iter().enumerate() { write_user(list + 4 * i as u64, userns::shown_gid(*id))?; }
    Ok(g.len() as u64)
}

pub fn sys_setgroups(size: u64, list: u64) -> SysResult {
    let size = size as i32;
    if size < 0 || size as usize > NGROUPS_MAX { return Err(EINVAL); }
    if !process::with_current(|p| p.caps[0] & 1 << CAP_SETGID != 0 && userns::may_setgroups(&p.cred.ns)) { return Err(EPERM); }
    if size > 0 && list == 0 { return Err(EFAULT); }
    let mut g = Vec::new();
    g.try_reserve_exact(size as usize).map_err(|_| ENOMEM)?;
    for i in 0..size as u64 { g.push(userns::arg(Which::Group, read_user::<u32>(list + 4 * i)?)?); }
    g.sort_unstable();
    with_cred(|c| c.groups = g);
    Ok(0)
}
