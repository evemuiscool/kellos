//! System V IPC: semaphore sets (`sem`) and shared memory segments (`shm`), with Linux's
//! rules (ipc/util.c) for what they have in common: keys, identifiers, permissions and
//! the structures of the *ctl calls. There is one IPC namespace. Not here: message queues.
//!
//! An identifier is `sequence << 15 | slot`, so the id of a removed object isn't soon
//! that of another one. Objects belong to nobody: they stay until IPC_RMID.
//!
//! Locking: each kind has one spinlock, for its table and everything in it. It is taken
//! inside `Mm::vm` (shm's VMA hooks), and only the scheduler lock is taken inside it; user
//! memory is never touched under it.
use crate::cred::{self, Cred};
use crate::process;
use crate::syscall::errno::*;
use alloc::vec::Vec;

pub mod sem;
pub mod shm;

pub const IPC_CREAT: u32 = 0o1000;
pub const IPC_EXCL: u32 = 0o2000;
pub const IPC_NOWAIT: u16 = 0o4000;
const IPC_PRIVATE: i32 = 0;

pub const IPC_RMID: u32 = 0;
pub const IPC_SET: u32 = 1;
pub const IPC_STAT: u32 = 2;
pub const IPC_INFO: u32 = 3;

const SLOT_BITS: u32 = 15;

/// Whose structures a call uses: a 64-bit program's, or a 32-bit Linux one's (the
/// "IPC_64" ones; the older generation is not supported).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Layout { Wide, Narrow }

/// Who is asking.
struct Caller { cred: Cred, caps: u64, pid: i32 }

impl Caller {
    fn get() -> Caller {
        let (cred, caps) = cred::with_current_cred(|c, caps| (c.clone(), caps));
        Caller { cred, caps, pid: current_tgid() }
    }
    fn capable(&self, cap: u32) -> bool { self.caps & 1 << cap != 0 }
}

/// A process id kept in an object, as the caller sees it.
fn shown_pid(pid: i32) -> i32 { crate::pidns::shown(pid as u64) as i32 }
fn current_tgid() -> i32 { process::try_with_current(|p| p.tgid as i32).unwrap_or(0) }

fn now() -> u64 { crate::time::unix_seconds() }

/// What every object has (Linux's kern_ipc_perm).
#[derive(Clone, Debug)]
struct Perm { id: i32, key: i32, uid: u32, gid: u32, cuid: u32, cgid: u32, mode: u32 }

impl Perm {
    fn new(id: i32, key: i32, flags: u32, c: &Caller) -> Perm {
        let (u, g) = (c.cred.euid, c.cred.egid);
        Perm { id, key, uid: u, gid: g, cuid: u, cgid: g, mode: flags & 0o777 }
    }

    /// May `c` do what `want` says (mode bits; any of the three positions)?
    fn check(&self, c: &Caller, want: u32) -> Result<(), i64> {
        let want = (want >> 6 | want >> 3 | want) & 7;
        let have = if c.cred.euid == self.uid || c.cred.euid == self.cuid { self.mode >> 6 }
            else if c.cred.in_group(self.gid) || c.cred.in_group(self.cgid) { self.mode >> 3 }
            else { self.mode };
        if want & !have != 0 && !c.capable(cred::CAP_IPC_OWNER) { return Err(EACCES); }
        Ok(())
    }

    /// IPC_SET and IPC_RMID are for the owner and the creator.
    fn check_owner(&self, c: &Caller) -> Result<(), i64> {
        if c.cred.euid == self.uid || c.cred.euid == self.cuid || c.capable(cred::CAP_SYS_ADMIN) { Ok(()) } else { Err(EPERM) }
    }

    fn set(&mut self, new: &NewPerm) {
        self.uid = new.uid;
        self.gid = new.gid;
        self.mode = self.mode & !0o777 | new.mode & 0o777;
    }
}

/// What IPC_SET takes from the caller's semid_ds or shmid_ds.
struct NewPerm { uid: u32, gid: u32, mode: u32 }

impl NewPerm {
    fn read(ptr: u64) -> Result<NewPerm, i64> {
        // key, uid, gid, cuid, cgid, mode: at the same places in both layouts (the mode
        // is 16 bits wide in the 32-bit one).
        let w: [u32; 6] = crate::syscall::read_user(ptr)?;
        let (uid, gid) = (crate::userns::arg(cred::Which::User, w[1])?, crate::userns::arg(cred::Which::Group, w[2])?);
        Ok(NewPerm { uid, gid, mode: w[5] & 0xffff })
    }
}

trait Object { fn perm(&self) -> &Perm; }

/// The table of one kind of object.
struct Ids<T> { slots: Vec<Option<T>>, seq: u16 }

impl<T: Object> Ids<T> {
    const fn new() -> Ids<T> { Ids { slots: Vec::new(), seq: 0 } }

    fn get(&mut self, id: i32) -> Result<&mut T, i64> {
        let slot = usize::try_from(id).map_err(|_| EINVAL)? & ((1 << SLOT_BITS) - 1);
        self.slots.get_mut(slot).and_then(|s| s.as_mut()).filter(|o| o.perm().id == id).ok_or(EINVAL)
    }

    /// By slot number (SEM_STAT, SHM_STAT).
    fn at(&mut self, slot: i32) -> Result<&mut T, i64> {
        usize::try_from(slot).ok().and_then(|s| self.slots.get_mut(s)).and_then(|s| s.as_mut()).ok_or(EINVAL)
    }

    fn iter(&self) -> impl Iterator<Item = &T> { self.slots.iter().flatten() }

    /// Highest slot in use (0 if there is none): what the INFO commands return.
    fn max_slot(&self) -> u64 { self.slots.len().saturating_sub(1) as u64 }

    /// Put in what `make` makes of its id, if there are fewer than `max`.
    fn insert(&mut self, max: usize, make: impl FnOnce(i32) -> T) -> Result<i32, i64> {
        let slot = self.slots.iter().position(|s| s.is_none()).unwrap_or(self.slots.len());
        if slot >= max { return Err(ENOSPC); }
        let id = (self.seq as i32) << SLOT_BITS | slot as i32;
        self.seq = self.seq.wrapping_add(1);
        let o = make(id);
        if slot == self.slots.len() { self.slots.push(Some(o)); } else { self.slots[slot] = Some(o); }
        Ok(id)
    }

    /// Take object `id` out. The caller drops it once the table is unlocked.
    fn remove(&mut self, id: i32) -> Option<T> {
        self.get(id).ok()?;
        let o = self.slots[id as usize & ((1 << SLOT_BITS) - 1)].take();
        while matches!(self.slots.last(), Some(None)) { self.slots.pop(); }
        o
    }

    /// The *get calls: the object that `key` and `flags` lead to, `None` to make one.
    /// `fits`: is an existing one what the caller asked for?
    fn find(&self, key: i32, flags: u32, c: &Caller, fits: impl FnOnce(&T) -> bool) -> Result<Option<i32>, i64> {
        if key == IPC_PRIVATE { return Ok(None); }
        match self.iter().find(|o| o.perm().key == key) {
            None if flags & IPC_CREAT == 0 => Err(ENOENT),
            None => Ok(None),
            Some(_) if flags & (IPC_CREAT | IPC_EXCL) == IPC_CREAT | IPC_EXCL => Err(EEXIST),
            Some(o) if !fits(o) => Err(EINVAL),
            Some(o) => o.perm().check(c, flags & 0o777).map(|_| Some(o.perm().id)),
        }
    }
}

/// Writes the structures of the *ctl calls in either layout.
struct Enc { b: Vec<u8>, wide: bool }

impl Enc {
    fn new(l: Layout) -> Enc { Enc { b: Vec::with_capacity(112), wide: l == Layout::Wide } }
    fn int(&mut self, v: u32) -> &mut Enc { self.b.extend_from_slice(&v.to_le_bytes()); self }
    /// An unsigned long.
    fn long(&mut self, v: u64) -> &mut Enc {
        if self.wide { self.b.extend_from_slice(&v.to_le_bytes()); self } else { self.int(v as u32) }
    }
    /// A time: one long, or two 32-bit halves.
    fn time(&mut self, v: u64) -> &mut Enc { self.b.extend_from_slice(&v.to_le_bytes()); self }
    /// struct ipc64_perm.
    fn perm(&mut self, p: &Perm) -> &mut Enc {
        let (u, g) = (crate::userns::shown_uid, crate::userns::shown_gid);
        for v in [p.key as u32, u(p.uid), g(p.gid), u(p.cuid), g(p.cgid), p.mode, p.id as u32 >> SLOT_BITS] { self.int(v); }
        if self.wide { self.int(0); }
        self.long(0).long(0)
    }
    fn write(&self, ptr: u64) -> Result<(), i64> { crate::syscall::copy_to_user(ptr, &self.b) }
}

#[cfg(test)]
struct Dummy(Perm);
#[cfg(test)]
impl Object for Dummy { fn perm(&self) -> &Perm { &self.0 } }

#[test_case]
fn ids_are_not_reused_soon() {
    let c = Caller { cred: Cred::ROOT, caps: 0, pid: 1 };
    let mut t: Ids<Dummy> = Ids::new();
    let add = |t: &mut Ids<Dummy>, key| t.insert(2, |id| Dummy(Perm::new(id, key, 0o600, &c)));
    let a = add(&mut t, 1).unwrap();
    let b = add(&mut t, 2).unwrap();
    assert_eq!(add(&mut t, 3), Err(ENOSPC));
    assert!(t.remove(a).is_some() && t.remove(a).is_none() && t.get(a).is_err());
    let a2 = add(&mut t, 1).unwrap();
    assert!(a2 != a && a2 & 0x7fff == a & 0x7fff && t.get(a).is_err() && t.get(a2).is_ok());
    assert!(t.remove(b).is_some() && t.max_slot() == 0 && t.get(-1).is_err());
}

#[test_case]
fn permissions_go_by_owner_group_and_others() {
    let who = |uid, gid| Caller { cred: Cred { euid: uid, fsgid: gid, ..Cred::ROOT }, caps: 0, pid: 1 };
    let p = Perm { id: 0, key: 0, uid: 5, gid: 6, cuid: 7, cgid: 8, mode: 0o640 };
    assert!(p.check(&who(5, 0), 0o600).is_ok() && p.check(&who(7, 0), 0o600).is_ok());
    assert!(p.check(&who(9, 6), 0o444).is_ok() && p.check(&who(9, 8), 0o222) == Err(EACCES));
    assert!(p.check(&who(9, 9), 0o444) == Err(EACCES) && p.check_owner(&who(9, 6)) == Err(EPERM));
}

#[test_case]
fn structures_have_linuxs_sizes() {
    let p = Perm { id: 3 << SLOT_BITS | 1, key: 0, uid: 0, gid: 0, cuid: 0, cgid: 0, mode: 0 };
    assert_eq!((Enc::new(Layout::Wide).perm(&p).b.len(), Enc::new(Layout::Narrow).perm(&p).b.len()), (48, 36));
    assert_eq!(Enc::new(Layout::Wide).perm(&p).b[24], 3);
}
