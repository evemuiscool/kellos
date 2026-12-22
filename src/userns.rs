//! User namespaces: each has its own user and group ids, mapped to the kernel's, and
//! capabilities that count only for what belongs to it (Linux's user_namespaces(7)).
//!
//! Credentials, inodes and IPC objects always hold *kernel* ids: those of the initial
//! namespace. Ids are translated where they cross to user space: `to_kernel` for ids a
//! program passes in (EINVAL if unmapped), `shown` for ids it sees (65534 if unmapped).
//! `None` as a namespace (`Ns`) is the initial one, where every id is itself.
//!
//! A process's capabilities (`Process::caps`) are relative to its own namespace:
//! `capable` says whether they count in another. Whoever created a namespace has every
//! capability in it, from its parent.
//!
//! Locks: `UserNs::maps` is a leaf, taken under SCHED or alone.
use crate::cred::{Cred, Which, CAP_SETGID, CAP_SETUID, CAP_SYS_ADMIN};
use crate::sync::SpinLock;
use crate::syscall::errno::{EINVAL, ENOSPC, EPERM};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub type Ns = Option<Arc<UserNs>>;

/// What an id without a mapping looks like (/proc/sys/kernel/overflowuid).
pub const OVERFLOW_ID: u32 = 65534;
/// Inode numbers of the initial namespaces (/proc/<pid>/ns, Linux's).
pub const INIT_USER_INO: u64 = 0xEFFF_FFFD;
const MAX_LEVEL: u32 = 32;
const MAX_EXTENTS: usize = 340;

static NEXT_INO: AtomicU64 = AtomicU64::new(0xF000_1000);
/// An inode number for a new namespace of any kind.
pub fn new_ino() -> u64 { NEXT_INO.fetch_add(1, Ordering::Relaxed) }

/// `count` ids from `first` in the namespace are the kernel ids from `kernel`.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extent { first: u32, kernel: u32, count: u32 }

#[derive(Default)]
struct Maps { uid: Vec<Extent>, gid: Vec<Extent>, no_setgroups: bool }

pub struct UserNs {
    pub parent: Ns,
    level: u32,
    /// Effective uid (kernel id) of the creator.
    owner: u32,
    pub ino: u64,
    maps: SpinLock<Maps>,
}

impl core::fmt::Debug for UserNs {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result { write!(f, "user:[{}]", self.ino) }
}

fn level(ns: &Ns) -> u32 { ns.as_ref().map_or(0, |n| n.level) }
pub fn ino(ns: &Ns) -> u64 { ns.as_ref().map_or(INIT_USER_INO, |n| n.ino) }
pub fn same(a: &Ns, b: &Ns) -> bool { ino(a) == ino(b) }

/// The kernel id of `id` in `ns`, if it has one.
pub fn to_kernel(ns: &Ns, w: Which, id: u32) -> Option<u32> {
    if id == u32::MAX { return None; }
    let Some(n) = ns else { return Some(id) };
    let m = n.maps.lock();
    let v = match w { Which::User => &m.uid, Which::Group => &m.gid };
    v.iter().find(|e| id >= e.first && id - e.first < e.count).map(|e| e.kernel + (id - e.first))
}

/// What kernel id `kid` is called in `ns`, if it has a name there.
pub fn from_kernel(ns: &Ns, w: Which, kid: u32) -> Option<u32> {
    let Some(n) = ns else { return Some(kid) };
    let m = n.maps.lock();
    let v = match w { Which::User => &m.uid, Which::Group => &m.gid };
    v.iter().find(|e| kid >= e.kernel && kid - e.kernel < e.count).map(|e| e.first + (kid - e.kernel))
}

/// `kid` as a program in `ns` sees it.
pub fn shown(ns: &Ns, w: Which, kid: u32) -> u32 {
    if kid == u32::MAX { return kid; }
    from_kernel(ns, w, kid).unwrap_or(OVERFLOW_ID)
}

/// The current process's namespace (the initial one before there are processes).
pub fn current() -> Ns { crate::process::try_with_current(|p| p.cred.ns.clone()).flatten() }
/// Kernel uid / gid as the current process sees it.
pub fn shown_uid(kid: u32) -> u32 { shown(&current(), Which::User, kid) }
pub fn shown_gid(kid: u32) -> u32 { shown(&current(), Which::Group, kid) }
/// An id argument of the current process.
pub fn arg(w: Which, id: u32) -> Result<u32, i64> { to_kernel(&current(), w, id).ok_or(EINVAL) }

/// Does a process with credentials `c` and effective capabilities `caps` have `cap` in
/// `ns` (Linux's cap_capable)?
pub fn capable(c: &Cred, caps: u64, ns: &Ns, cap: u32) -> bool {
    let mut ns = ns.clone();
    loop {
        if same(&ns, &c.ns) { return caps & 1 << cap != 0; }
        if level(&ns) <= level(&c.ns) { return false; }
        let n = ns.expect("the initial namespace has level 0");
        if same(&n.parent, &c.ns) && n.owner == c.euid { return true; }
        ns = n.parent.clone();
    }
}

/// `capable` for the current process.
pub fn current_capable(ns: &Ns, cap: u32) -> bool {
    crate::process::try_with_current(|p| capable(&p.cred, p.caps[0], ns, cap)).unwrap_or(true)
}

/// May a process in this namespace call setgroups? Not before gid_map is written, nor
/// after "deny" was written to /proc/<pid>/setgroups.
pub fn may_setgroups(ns: &Ns) -> bool {
    ns.as_ref().is_none_or(|n| { let m = n.maps.lock(); !m.gid.is_empty() && !m.no_setgroups })
}

/// A new namespace made by a process with credentials `c`: no ids mapped yet.
pub fn create(c: &Cred) -> Result<Arc<UserNs>, i64> {
    if level(&c.ns) >= MAX_LEVEL { return Err(ENOSPC); }
    if from_kernel(&c.ns, Which::User, c.euid).is_none() || from_kernel(&c.ns, Which::Group, c.egid).is_none() { return Err(EPERM); }
    let no_setgroups = c.ns.as_ref().is_some_and(|n| n.maps.lock().no_setgroups);
    Ok(Arc::new(UserNs {
        parent: c.ns.clone(), level: level(&c.ns) + 1, owner: c.euid, ino: new_ino(),
        maps: SpinLock::new(Maps { no_setgroups, ..Default::default() }),
    }))
}

// ---------------- /proc/<pid>/{uid_map,gid_map,setgroups} ----------------

/// The map's lines, the kernel's ids as `reader` calls them (its parent's names, for a
/// reader in the namespace itself).
pub fn show_map(ns: &Ns, w: Which, reader: &Ns) -> String {
    let Some(n) = ns else { return format!("{:10} {:10} {:10}\n", 0, 0, u32::MAX) };
    let v = { let m = n.maps.lock(); match w { Which::User => m.uid.clone(), Which::Group => m.gid.clone() } };
    let lower = if same(ns, reader) { &n.parent } else { reader };
    v.iter().map(|e| format!("{:10} {:10} {:10}\n", e.first, from_kernel(lower, w, e.kernel).unwrap_or(u32::MAX), e.count)).collect()
}

pub fn show_setgroups(ns: &Ns) -> &'static str {
    if ns.as_ref().is_some_and(|n| n.maps.lock().no_setgroups) { "deny\n" } else { "allow\n" }
}

/// Lines of "first lower count": at least one, none empty, wrapping or overlapping.
fn parse_map(buf: &[u8]) -> Result<Vec<(u32, u32, u32)>, i64> {
    let s = core::str::from_utf8(buf).map_err(|_| EINVAL)?;
    let mut v: Vec<(u32, u32, u32)> = Vec::new();
    for line in s.strip_suffix('\n').unwrap_or(s).split('\n') {
        let mut it = line.split_ascii_whitespace().map(|x| x.parse::<u32>().map_err(|_| EINVAL));
        let mut next = || it.next().unwrap_or(Err(EINVAL));
        let (a, b, n) = (next()?, next()?, next()?);
        if it.next().is_some() || n == 0 || a.checked_add(n).is_none() || b.checked_add(n).is_none() { return Err(EINVAL); }
        let meets = |x: u32, y: u32, m: u32| x < y + m && y < x + n;
        if v.iter().any(|&(x, y, m)| meets(a, x, m) || meets(b, y, m)) || v.len() == MAX_EXTENTS { return Err(EINVAL); }
        v.push((a, b, n));
    }
    Ok(v)
}

/// Set the map, once, by a process now in `writer`. `opener`, `caps`: of whoever opened
/// the file (what a more privileged program that was handed the descriptor may do
/// doesn't count). Without CAP_SETUID/CAP_SETGID in the parent namespace, only the
/// creator's own id can be mapped, and a group only once setgroups is off: else leaving
/// a group that is denied access to a file would get it.
pub fn write_map(ns: &Ns, w: Which, buf: &[u8], writer: &Ns, opener: &Cred, caps: u64) -> Result<(), i64> {
    let Some(n) = ns else { return Err(EPERM) };
    let lines = parse_map(buf)?;
    if !capable(opener, caps, ns, CAP_SYS_ADMIN) || !(same(writer, ns) || same(writer, &n.parent)) { return Err(EPERM); }
    let cap = match w { Which::User => CAP_SETUID, Which::Group => CAP_SETGID };
    let own_id = match (&lines[..], w) {
        (&[(_, id, 1)], _) if n.owner != opener.euid || to_kernel(&n.parent, w, id).is_none() => false,
        (&[(_, id, 1)], Which::User) => to_kernel(&n.parent, w, id) == Some(opener.euid),
        (&[(_, id, 1)], Which::Group) => n.maps.lock().no_setgroups && to_kernel(&n.parent, w, id) == Some(opener.egid),
        _ => false,
    };
    if !own_id && !(current_capable(&n.parent, cap) && capable(opener, caps, &n.parent, cap)) { return Err(EPERM); }
    let mut new = Vec::new();
    for (first, lower, count) in lines {
        // The whole range must lie in one extent of the parent's map.
        let (kernel, last) = (to_kernel(&n.parent, w, lower).ok_or(EPERM)?, to_kernel(&n.parent, w, lower + (count - 1)).ok_or(EPERM)?);
        if last.checked_sub(kernel) != Some(count - 1) { return Err(EPERM); }
        new.push(Extent { first, kernel, count });
    }
    let mut m = n.maps.lock();
    if let Which::Group = w { if own_id && !m.no_setgroups { return Err(EPERM); } }
    let v = match w { Which::User => &mut m.uid, Which::Group => &mut m.gid };
    if !v.is_empty() { return Err(EPERM); }
    *v = new;
    Ok(())
}

pub fn write_setgroups(ns: &Ns, buf: &[u8], opener: &Cred, caps: u64) -> Result<(), i64> {
    if !capable(opener, caps, ns, CAP_SYS_ADMIN) { return Err(EPERM); }
    let deny = match buf.trim_ascii_end() { b"allow" => false, b"deny" => true, _ => return Err(EINVAL) };
    let Some(n) = ns else { return if deny { Err(EPERM) } else { Ok(()) } };
    let mut m = n.maps.lock();
    // "deny" is for good, and too late once groups are mapped.
    if m.no_setgroups != deny && (m.no_setgroups || !m.gid.is_empty()) { return Err(EPERM); }
    m.no_setgroups = deny;
    Ok(())
}

#[test_case]
fn map_lines() {
    assert_eq!(parse_map(b"0 1000 1\n"), Ok(alloc::vec![(0, 1000, 1)]));
    assert_eq!(parse_map(b"0 1000 1\n1 2000 5").map(|v| v.len()), Ok(2));
    for bad in [&b""[..], b"0 0", b"0 0 0", b"0 0 1 2", b"0 0 4\n3 9 1", b"0 0 4\n9 3 1", b"4294967295 0 1", b"x 0 1", b"0 0 1\n\n"] {
        assert_eq!(parse_map(bad), Err(EINVAL));
    }
}

#[test_case]
fn ids_and_capabilities_across_namespaces() {
    let user = Cred { uid: 1000, euid: 1000, egid: 1000, gid: 1000, ..Cred::ROOT };
    let a = create(&user).unwrap();
    a.maps.lock().uid = alloc::vec![Extent { first: 0, kernel: 1000, count: 1 }, Extent { first: 10, kernel: 5000, count: 10 }];
    a.maps.lock().gid = alloc::vec![Extent { first: 0, kernel: 1000, count: 1 }];
    let ns = Some(a);
    assert_eq!((to_kernel(&ns, Which::User, 0), to_kernel(&ns, Which::User, 19), to_kernel(&ns, Which::User, 20)), (Some(1000), Some(5009), None));
    assert_eq!((shown(&ns, Which::User, 5001), shown(&ns, Which::User, 0)), (11, OVERFLOW_ID));
    let inside = Cred { ns: ns.clone(), ..user.clone() };
    let b = Some(create(&inside).unwrap());
    let all = crate::process::CAP_FULL;
    // Full capabilities inside count there and below, never outside.
    assert!(capable(&inside, all, &ns, CAP_SYS_ADMIN) && capable(&inside, all, &b, CAP_SYS_ADMIN) && !capable(&inside, all, &None, CAP_SYS_ADMIN));
    // The creator has them from outside without any; another user doesn't; root does.
    let other = Cred { euid: 1001, ..user.clone() };
    assert!(capable(&user, 0, &ns, CAP_SYS_ADMIN) && capable(&user, 0, &b, CAP_SYS_ADMIN) && !capable(&other, 0, &ns, CAP_SYS_ADMIN));
    assert!(capable(&Cred::ROOT, all, &b, CAP_SYS_ADMIN));
}
