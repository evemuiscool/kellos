//! Superblocks, filesystem types and the mount table.
//!
//! A `SuperBlock` is one mounted filesystem instance: its device number (st_dev), its
//! `FileSystem` operations and its inode cache (inode number -> the one live `Inode`).
//! A `Mount` attaches a superblock's root dentry to a dentry (the mount point) of a
//! parent mount. A `Path` is (mount, dentry): the dentry alone doesn't say which mount
//! it was reached through, and `..` at a mount's root must go to the parent mount.
//!
//! Mount namespaces (`MntNs`): every mount in the table belongs to one, and the tree a
//! process sees is that of its root directory. CLONE_NEWNS copies the whole tree. In a
//! namespace made by a new user namespace the copies are *locked*: they can't be
//! unmounted one by one (which would show what they hide), nor lose read-only, nosuid,
//! nodev or noexec. Changes never propagate between namespaces: every mount is private,
//! so MS_PRIVATE and MS_SLAVE have nothing to do and MS_SHARED is refused.
//!
//! Locks: `MOUNTS` (the table) is a SpinLockNoIrq; each mount's `at` is a leaf, taken
//! under it or alone; superblock icache locks are leaves. `mount`/`umount` serialize on `NAMESPACE` (a sleeping lock held
//! across syncing a filesystem being unmounted).
use super::dentry::{self, Dentry, DentryRef};
use super::{InodeRef, Result, StatFs};
use crate::sync::{Mutex, SpinLockNoIrq};
use crate::syscall::errno::*;
use crate::userns::{self, Ns};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_REMOUNT: u64 = 32;
pub const MS_BIND: u64 = 4096;
pub const MS_MOVE: u64 = 8192;
pub const MS_REC: u64 = 16384;
pub const MS_SILENT: u64 = 32768;
pub const MS_UNBINDABLE: u64 = 1 << 17;
pub const MS_PRIVATE: u64 = 1 << 18;
pub const MS_SLAVE: u64 = 1 << 19;
pub const MS_SHARED: u64 = 1 << 20;
/// Mounts in one namespace, at most (Linux's fs.mount-max): anyone can make them, in a
/// user namespace, and recursive binds double.
pub const MOUNT_MAX: usize = 2048;
/// The flags a mount (rather than its filesystem) has.
pub const MNT_FLAGS: u64 = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC;
/// The initial mount namespace's inode number (/proc/<pid>/ns/mnt, Linux's).
pub const INIT_MNT_INO: u64 = 0xF000_0000;
pub const MNT_FORCE: u64 = 1;
pub const MNT_DETACH: u64 = 2;

/// A filesystem type: creates superblocks (mount).
pub trait FileSystemType: Send + Sync {
    fn name(&self) -> &'static str;
    /// Make a new instance. `source` is the device (or a name, for virtual filesystems).
    /// Returns the superblock and its root inode.
    fn mount(&self, source: &str, flags: u64, data: &str) -> Result<(Arc<SuperBlock>, InodeRef)>;
    /// The device number of the block device `source`, for filesystems that are on one.
    fn device(&self, _source: &str) -> Result<Option<u64>> { Ok(None) }
}

/// One mounted filesystem's operations (Linux's super_operations).
#[allow(unused_variables)]
pub trait FileSystem: Send + Sync {
    fn statfs(&self, sb: &SuperBlock) -> Result<StatFs>;
    /// Write back everything (page cache data has already been written by the VFS when
    /// `sync` is called; this is for the filesystem's own metadata). `wait`: until it is
    /// on the device.
    fn sync(&self, sb: &SuperBlock, wait: bool) -> Result<()> { Ok(()) }
    /// Last unmount: final writeback, mark the filesystem clean.
    fn umount(&self, sb: &SuperBlock) -> Result<()> { Ok(()) }
    /// Switch between read-only and read-write.
    fn remount(&self, sb: &SuperBlock, flags: u64) -> Result<()> { Ok(()) }
    /// For the filesystem to get its own type back.
    fn as_any(&self) -> &dyn core::any::Any;
}

pub struct SuperBlock {
    /// st_dev of everything on it.
    pub dev: u64,
    pub fs_type: &'static str,
    /// statfs f_type.
    pub magic: u64,
    pub block_size: u32,
    /// MS_RDONLY etc.
    pub flags: AtomicU64,
    /// What /proc/mounts shows as the device.
    pub source: String,
    pub fs: Box<dyn FileSystem>,
    icache: SpinLockNoIrq<BTreeMap<u64, Weak<super::Inode>>>,
    /// Serializes cross-directory renames (Linux's s_vfs_rename_mutex).
    pub rename_lock: Mutex<()>,
    /// Mounts of this superblock.
    pub mounts: AtomicU32,
    /// Names are case-insensitive (FAT): the dentry cache folds case (`dentry::key`).
    pub casefold: AtomicBool,
    /// `Mount`s that exist, in the tree or not (still in use after MNT_DETACH).
    live: AtomicU32,
    /// The user namespace it was mounted in, whose administrators may remount it.
    owner: SpinLockNoIrq<Ns>,
}

impl SuperBlock {
    pub fn new(dev: u64, fs_type: &'static str, magic: u64, block_size: u32, flags: u64, source: &str, fs: Box<dyn FileSystem>) -> Arc<SuperBlock> {
        Arc::new(SuperBlock {
            dev, fs_type, magic, block_size, flags: AtomicU64::new(flags), source: String::from(source), fs,
            icache: SpinLockNoIrq::new(BTreeMap::new()), rename_lock: Mutex::new(()), mounts: AtomicU32::new(0),
            casefold: AtomicBool::new(false), live: AtomicU32::new(0), owner: SpinLockNoIrq::new(None),
        })
    }

    pub fn read_only(&self) -> bool { self.flags.load(Ordering::Relaxed) & MS_RDONLY != 0 }
    pub fn check_writable(&self) -> Result<()> { if self.read_only() { Err(EROFS) } else { Ok(()) } }

    /// The live inode `ino`, or a new one from `make` (which may sleep: reading it from
    /// disk). At most one `Inode` per number exists at a time.
    pub fn iget(&self, ino: u64, make: impl FnOnce() -> Result<InodeRef>) -> Result<InodeRef> {
        if let Some(i) = self.icache.lock().get(&ino).and_then(|w| w.upgrade()) { return Ok(i); }
        let new = make()?;
        let mut c = self.icache.lock();
        if let Some(i) = c.get(&ino).and_then(|w| w.upgrade()) {
            drop(c);
            drop(new); // someone else made it while we slept: theirs wins
            return Ok(i);
        }
        c.insert(ino, Arc::downgrade(&new));
        Ok(new)
    }

    /// The live inode `ino`, if there is one.
    pub fn ifind(&self, ino: u64) -> Option<InodeRef> { self.icache.lock().get(&ino).and_then(|w| w.upgrade()) }

    /// Register an inode the filesystem just created.
    pub fn iadd(&self, inode: &InodeRef) { self.icache.lock().insert(inode.ino, Arc::downgrade(inode)); }

    /// Every live inode (for sync).
    pub fn inodes(&self) -> Vec<InodeRef> { self.icache.lock().values().filter_map(|w| w.upgrade()).collect() }

    pub(crate) fn forget_inode(&self, ino: u64) {
        let mut c = self.icache.lock();
        if c.get(&ino).is_some_and(|w| w.strong_count() == 0) { c.remove(&ino); }
    }

    /// Write back this filesystem: page-cache data first, then its metadata.
    pub fn sync(&self, wait: bool) -> Result<()> {
        let r1 = super::pagecache::writeback_sb(self, wait);
        let r2 = self.fs.sync(self, wait);
        r1.and(r2)
    }
}

/// A mounted filesystem in the tree.
pub struct Mount {
    pub id: u64,
    pub sb: Arc<SuperBlock>,
    /// The superblock's root dentry.
    pub root: DentryRef,
    /// Where it is mounted: the mount we sit in, and the dentry of it we cover (None: a
    /// namespace's root mount, unmounted ones, and internal mounts like pipefs that are
    /// never in the tree).
    at: SpinLockNoIrq<Option<Path>>,
    pub flags: AtomicU64,
    /// The namespace it is in (`MntNs::ino`); 0: none.
    ns: AtomicU64,
    /// Came from a more privileged namespace: can't be unmounted or moved on its own.
    locked: AtomicBool,
    /// Those of `flags` that a more privileged namespace set: they can't be cleared.
    locked_flags: AtomicU64,
    /// MS_UNBINDABLE: left out of bind mounts.
    unbindable: AtomicBool,
}

impl Mount {
    pub fn attached_at(&self) -> Option<Path> { self.at.lock().clone() }
    /// Is it mounted directly on `parent`?
    fn is_on(&self, parent: &Arc<Mount>) -> bool { self.at.lock().as_ref().is_some_and(|p| Arc::ptr_eq(&p.mnt, parent)) }
    fn covers(&self, d: &DentryRef) -> bool { self.at.lock().as_ref().is_some_and(|p| Arc::ptr_eq(&p.dentry, d)) }
    /// Is flag `f` (MS_*) set?
    pub fn has(&self, f: u64) -> bool { self.flags.load(Ordering::Relaxed) & f != 0 }
}

impl Drop for Mount {
    fn drop(&mut self) { self.sb.live.fetch_sub(1, Ordering::Relaxed); }
}

/// A mount namespace. The initial one has no `MntNs`: processes there have `None`.
pub struct MntNs {
    pub ino: u64,
    /// Whose CAP_SYS_ADMIN may change it.
    pub owner: Ns,
    root: SpinLockNoIrq<Arc<Mount>>,
}

impl MntNs {
    pub fn root_path(&self) -> Path { let m = self.root.lock().clone(); Path { dentry: m.root.clone(), mnt: m } }
}

impl Drop for MntNs {
    /// The last process left: unmount everything in it.
    fn drop(&mut self) {
        let ino = self.ino;
        run_or_defer(Box::new(move || {
            let _ns = NAMESPACE.lock();
            let _ = detach(in_ns(ino), 0);
        }));
    }
}

/// A location in the tree: which mount, which dentry in it.
#[derive(Clone)]
pub struct Path { pub mnt: Arc<Mount>, pub dentry: DentryRef }

impl Path {
    /// The inode (paths given out by lookups are always positive).
    pub fn inode(&self) -> InodeRef { self.dentry.inode().expect("negative dentry in a path") }
    pub fn same(&self, o: &Path) -> bool { Arc::ptr_eq(&self.mnt, &o.mnt) && Arc::ptr_eq(&self.dentry, &o.dentry) }
    pub fn is_mount_root(&self) -> bool { Arc::ptr_eq(&self.dentry, &self.mnt.root) }
    /// EROFS if the filesystem, or this mount of it, is read-only.
    pub fn check_writable(&self) -> Result<()> { if self.mnt.has(MS_RDONLY) { Err(EROFS) } else { self.mnt.sb.check_writable() } }
    /// Is it `top`, or somewhere below it?
    fn is_under(&self, top: &Path) -> bool {
        let mut p = self.clone();
        loop {
            if Arc::ptr_eq(&p.mnt, &top.mnt) { return super::namei::is_ancestor(&top.dentry, &p.dentry); }
            let Some(up) = p.mnt.attached_at() else { return false };
            p = up;
        }
    }
}

static MOUNTS: SpinLockNoIrq<Vec<Arc<Mount>>> = SpinLockNoIrq::new(Vec::new());
static ROOT: spin::Once<Arc<Mount>> = spin::Once::new();
static NEXT_MNT_ID: AtomicU64 = AtomicU64::new(1);
/// Serializes mount and umount.
static NAMESPACE: Mutex<()> = Mutex::new(());

/// The root of the global namespace.
pub fn root_path() -> Path {
    let m = ROOT.get().expect("vfs::init not called").clone();
    Path { dentry: m.root.clone(), mnt: m }
}

pub fn root_mounted() -> bool { ROOT.get().is_some() }

fn new_mount(sb: Arc<SuperBlock>, root: DentryRef, flags: u64) -> Arc<Mount> {
    sb.live.fetch_add(1, Ordering::Relaxed);
    Arc::new(Mount {
        id: NEXT_MNT_ID.fetch_add(1, Ordering::Relaxed), sb, root, at: SpinLockNoIrq::new(None), flags: AtomicU64::new(flags & MNT_FLAGS),
        ns: AtomicU64::new(0), locked: AtomicBool::new(false), locked_flags: AtomicU64::new(0), unbindable: AtomicBool::new(false),
    })
}

/// Make `sb` (with root inode `root`) the root of the namespace. Once, at boot.
pub fn set_root(sb: Arc<SuperBlock>, root: InodeRef) {
    let d = Dentry::new_root(&sb, root);
    let m = new_mount(sb, d, 0);
    publish(&m, None, INIT_MNT_INO);
    ROOT.call_once(|| m);
}

/// A mount outside the tree (pipefs, sockfs): files live on it, nothing can reach it
/// by name.
pub fn kern_mount(sb: Arc<SuperBlock>, root: InodeRef) -> Arc<Mount> {
    let d = Dentry::new_root(&sb, root);
    sb.mounts.fetch_add(1, Ordering::Relaxed);
    new_mount(sb, d, 0)
}

/// The mount on top of `dentry` in `mnt`, if any (the most recent, if stacked).
pub fn lookup_mnt(mnt: &Arc<Mount>, dentry: &DentryRef) -> Option<Arc<Mount>> {
    if !dentry.is_mountpoint() { return None; }
    MOUNTS.lock().iter().rev().find(|m| m.is_on(mnt) && m.covers(dentry)).cloned()
}

/// Every mount of every namespace, in mount order.
pub fn mounts() -> Vec<Arc<Mount>> { MOUNTS.lock().clone() }

/// The mounts of namespace `ino`.
pub fn in_ns(ino: u64) -> Vec<Arc<Mount>> { MOUNTS.lock().iter().filter(|m| m.ns.load(Ordering::Relaxed) == ino).cloned().collect() }

// ---------------- namespaces ----------------

/// The current process's mount namespace (None: the initial one).
fn current_ns() -> Option<Arc<MntNs>> { crate::process::try_with_current(|p| p.mnt_ns.clone()).flatten() }
pub fn ino_of(ns: &Option<Arc<MntNs>>) -> u64 { ns.as_ref().map_or(INIT_MNT_INO, |n| n.ino) }
fn current_ino() -> u64 { ino_of(&current_ns()) }

/// May the current process change its mount namespace?
pub fn may_mount() -> bool {
    let owner = current_ns().and_then(|n| n.owner.clone());
    userns::current_capable(&owner, crate::cred::CAP_SYS_ADMIN)
}

/// Is `m` in the current process's namespace?
fn ours(m: &Arc<Mount>) -> bool { m.ns.load(Ordering::Relaxed) == current_ino() }

/// Is something mounted on `d` in the current process's namespace? Its name can't be
/// removed then. (Mounts on it elsewhere don't stop that: `detach_from`.)
pub fn busy(d: &DentryRef) -> bool {
    if !d.is_mountpoint() { return false; }
    let ino = current_ino();
    MOUNTS.lock().iter().any(|m| m.ns.load(Ordering::Relaxed) == ino && m.covers(d))
}

/// `d`'s name was removed: whatever other namespaces have mounted on it goes.
pub fn detach_from(d: &DentryRef) {
    if !d.is_mountpoint() || d.is_hashed() { return; }
    let _ns = NAMESPACE.lock();
    for m in mounts() { if m.covers(d) { let _ = detach(subtree(&m), 0); } }
}

/// `m` and everything mounted below it, parents first.
fn subtree(m: &Arc<Mount>) -> Vec<Arc<Mount>> {
    let all = in_ns(m.ns.load(Ordering::Relaxed));
    let mut v = alloc::vec![m.clone()];
    let mut i = 0;
    while i < v.len() {
        let p = v[i].clone();
        v.extend(all.iter().filter(|c| c.is_on(&p)).cloned());
        i += 1;
    }
    v
}

/// Put `m` in the table, mounted on `at`, in namespace `ns`. With NAMESPACE held.
fn publish(m: &Arc<Mount>, at: Option<Path>, ns: u64) {
    if let Some(p) = &at { p.dentry.mounted.fetch_add(1, Ordering::Relaxed); }
    m.sb.mounts.fetch_add(1, Ordering::Relaxed);
    m.ns.store(ns, Ordering::Relaxed);
    *m.at.lock() = at;
    MOUNTS.lock().push(m.clone());
}

/// Mount `m`, already in the table, somewhere else. With NAMESPACE held.
fn move_to(m: &Arc<Mount>, at: Option<Path>) {
    if let Some(p) = &at { p.dentry.mounted.fetch_add(1, Ordering::Relaxed); }
    let old = { let _t = MOUNTS.lock(); core::mem::replace(&mut *m.at.lock(), at) };
    if let Some(p) = &old { p.dentry.mounted.fetch_sub(1, Ordering::Relaxed); }
}

/// Take `list` out of the table. A filesystem mounted nowhere else is synced, and
/// finished if nothing uses it (or with MNT_FORCE). With NAMESPACE held.
fn detach(list: Vec<Arc<Mount>>, flags: u64) -> Result<()> {
    MOUNTS.lock().retain(|x| !list.iter().any(|m| Arc::ptr_eq(m, x)));
    for m in &list {
        m.ns.store(0, Ordering::Relaxed);
        let at = m.at.lock().take();
        if let Some(p) = &at { p.dentry.mounted.fetch_sub(1, Ordering::Relaxed); }
    }
    let mut res = Ok(());
    // Innermost first.
    for m in list.into_iter().rev() {
        let sb = m.sb.clone();
        drop(m);
        if sb.mounts.fetch_sub(1, Ordering::Relaxed) != 1 { continue; }
        let r = sb.sync(true);
        dentry::purge_sb(&sb);
        // Detached but still in use: synced now, finished when the last user lets go
        // (except at shutdown, MNT_FORCE: nothing runs after it).
        let in_use = sb.live.load(Ordering::Relaxed) != 0;
        let r = r.and_then(|_| if !in_use || flags & MNT_FORCE != 0 { sb.fs.umount(&sb) } else { Ok(()) });
        res = res.and(r);
    }
    res
}

/// Copies of `src.mnt` from `src.dentry` down and, if `recursive`, of what is mounted
/// there: (original, copy, where among the copies), parents first.
/// `bind`: for a bind mount, which leaves out unbindable mounts.
fn copy_tree(src: &Path, recursive: bool, bind: bool) -> Vec<(Arc<Mount>, Arc<Mount>, Option<Path>)> {
    let copy = |m: &Arc<Mount>, root: DentryRef| {
        let n = new_mount(m.sb.clone(), root, m.flags.load(Ordering::Relaxed));
        n.locked.store(m.locked.load(Ordering::Relaxed), Ordering::Relaxed);
        n.locked_flags.store(m.locked_flags.load(Ordering::Relaxed), Ordering::Relaxed);
        n.unbindable.store(m.unbindable.load(Ordering::Relaxed), Ordering::Relaxed);
        n
    };
    let mut v = alloc::vec![(src.mnt.clone(), copy(&src.mnt, src.dentry.clone()), None)];
    if !recursive { return v; }
    let all = in_ns(src.mnt.ns.load(Ordering::Relaxed));
    let mut i = 0;
    while i < v.len() {
        let (old, new) = (v[i].0.clone(), v[i].1.clone());
        for c in &all {
            let Some(at) = c.attached_at().filter(|p| Arc::ptr_eq(&p.mnt, &old)) else { continue };
            if i == 0 && !super::namei::is_ancestor(&src.dentry, &at.dentry) || bind && c.unbindable.load(Ordering::Relaxed) { continue; }
            v.push((c.clone(), copy(c, c.root.clone()), Some(Path { mnt: new.clone(), dentry: at.dentry })));
        }
        i += 1;
    }
    v
}

/// CLONE_NEWNS: a copy of the current namespace for a process whose root and working
/// directory are `fs` (moved to the copies), owned by user namespace `owner`.
pub fn copy_ns(fs: &mut super::FsContext, owner: Ns) -> Arc<MntNs> {
    let _ns = NAMESPACE.lock();
    let old = current_ns();
    let root = old.as_ref().map_or_else(root_path, |n| n.root_path());
    let less_privileged = !userns::same(&owner, &old.as_ref().and_then(|n| n.owner.clone()));
    let tree = copy_tree(&root, true, false);
    let ns = Arc::new(MntNs { ino: userns::new_ino(), owner, root: SpinLockNoIrq::new(tree[0].1.clone()) });
    for (m, new, at) in tree {
        if less_privileged {
            new.locked.store(true, Ordering::Relaxed);
            new.locked_flags.store(new.flags.load(Ordering::Relaxed), Ordering::Relaxed);
        }
        for p in [&mut fs.root, &mut fs.cwd] { if Arc::ptr_eq(&p.mnt, &m) { p.mnt = new.clone(); } }
        publish(&new, at, ns.ino);
    }
    ns
}

/// pivot_root(2): the mount at `new` becomes the root of the current namespace, and the
/// one that was goes to `put_old`, at or below `new`. Every process whose root or
/// working directory was the old root gets the new one. Not in the initial namespace,
/// whose root the kernel uses.
pub fn pivot_root(new: &Path, put_old: &Path) -> Result<()> {
    let _ns = NAMESPACE.lock();
    if !new.inode().is_dir() || !put_old.inode().is_dir() { return Err(ENOTDIR); }
    let root = super::current_root();
    let Some(ns) = current_ns() else { return Err(EINVAL) };
    if !ours(&root.mnt) || !ours(&new.mnt) || !ours(&put_old.mnt) || new.mnt.locked.load(Ordering::Relaxed) { return Err(EINVAL); }
    if !new.dentry.is_hashed() && !new.dentry.is_root() { return Err(ENOENT); }
    if Arc::ptr_eq(&new.mnt, &root.mnt) || Arc::ptr_eq(&put_old.mnt, &root.mnt) { return Err(EBUSY); }
    if !root.is_mount_root() || !new.is_mount_root() || !put_old.is_under(new) || !new.is_under(&root) { return Err(EINVAL); }
    let above = root.mnt.attached_at();
    // The new root is as locked in place as the old one was.
    new.mnt.locked.store(root.mnt.locked.swap(false, Ordering::Relaxed), Ordering::Relaxed);
    if above.is_none() { *ns.root.lock() = new.mnt.clone(); }
    move_to(&new.mnt, above);
    move_to(&root.mnt, Some(put_old.clone()));
    crate::process::replace_root(&root, new);
    Ok(())
}

// ---------------- filesystem types ----------------

static TYPES: SpinLockNoIrq<Vec<&'static dyn FileSystemType>> = SpinLockNoIrq::new(Vec::new());

pub fn register_fs(t: &'static dyn FileSystemType) {
    let mut v = TYPES.lock();
    if !v.iter().any(|x| x.name() == t.name()) { v.push(t); }
}

pub fn find_fs(name: &str) -> Option<&'static dyn FileSystemType> { TYPES.lock().iter().find(|t| t.name() == name).copied() }

pub fn fs_types() -> Vec<&'static str> { TYPES.lock().iter().map(|t| t.name()).collect() }

static NEXT_ANON_DEV: AtomicU32 = AtomicU32::new(1);

/// A device number for a filesystem without a device (tmpfs, proc, ...): major 0.
pub fn anon_dev() -> u64 { super::makedev(0, NEXT_ANON_DEV.fetch_add(1, Ordering::Relaxed)) }

// ---------------- mount / umount ----------------

/// mount(2) by a process that `may_mount`, or by the kernel: a new filesystem of type
/// `fstype` from `source` on `target`, or what MS_REMOUNT, MS_BIND, MS_MOVE or a
/// propagation flag says.
pub fn do_mount(source: &str, target: &Path, fstype: &str, flags: u64, data: &str) -> Result<()> {
    const PROPAGATION: u64 = MS_UNBINDABLE | MS_PRIVATE | MS_SLAVE | MS_SHARED;
    let _ns = NAMESPACE.lock();
    if !ours(&target.mnt) { return Err(EINVAL); }
    if flags & MS_REMOUNT != 0 { return remount(target, flags); }
    if flags & MS_BIND != 0 {
        let src = source_path(source)?;
        return bind_locked(&src, target, flags & MS_REC != 0);
    }
    if flags & PROPAGATION != 0 {
        let kind = flags & !(MS_REC | MS_SILENT);
        if !kind.is_power_of_two() || !target.is_mount_root() || kind == MS_SHARED { return Err(EINVAL); }
        let list = if flags & MS_REC != 0 { subtree(&target.mnt) } else { alloc::vec![target.mnt.clone()] };
        for m in list { m.unbindable.store(kind == MS_UNBINDABLE, Ordering::Relaxed); }
        return Ok(());
    }
    if flags & MS_MOVE != 0 {
        let src = source_path(source)?;
        if !src.is_mount_root() || !ours(&src.mnt) || src.mnt.locked.load(Ordering::Relaxed) || src.mnt.attached_at().is_none() { return Err(EINVAL); }
        check_target(&src, target)?;
        if target.is_under(&src) { return Err(ELOOP); }
        move_to(&src.mnt, Some(target.clone()));
        return Ok(());
    }
    if !target.inode().is_dir() { return Err(ENOTDIR); }
    if in_ns(current_ino()).len() >= MOUNT_MAX { return Err(ENOSPC); }
    let t = find_fs(fstype).ok_or(ENODEV)?;
    let user_ns = userns::current();
    // In a user namespace: only what gives access to nothing that exists.
    let allowed = match t.name() { "tmpfs" | "ramfs" => true, "proc" => may_mount_proc(&user_ns), _ => false };
    if user_ns.is_some() && !allowed { return Err(EPERM); }
    // A device has one filesystem, however often it is mounted: a second one would not
    // see what the first has changed and not yet written, and overwrite it.
    if let Some(dev) = t.device(source)? {
        if let Some(m) = mounts().into_iter().find(|m| m.sb.dev == dev) {
            // EROFS, on which mount(8) tries read-only. (Linux: EBUSY either way.)
            match (m.sb.read_only(), flags & MS_RDONLY != 0) {
                (true, false) => return Err(EROFS),
                (false, true) => return Err(EBUSY),
                _ => {}
            }
            let mut root = m.root.clone();
            while let Some(p) = root.parent() { root = p; }
            if !target.dentry.is_hashed() && !target.dentry.is_root() { return Err(ENOENT); }
            publish(&new_mount(m.sb.clone(), root, flags), Some(target.clone()), target.mnt.ns.load(Ordering::Relaxed));
            return Ok(());
        }
        // Unmounted with MNT_DETACH, and still in use.
        let mut on = ON_DEVICES.lock();
        on.retain(|s| s.strong_count() != 0);
        if on.iter().filter_map(|s| s.upgrade()).any(|s| s.dev == dev && s.live.load(Ordering::Relaxed) != 0) { return Err(EBUSY); }
    }
    let (sb, root) = t.mount(source, flags & (MNT_FLAGS | MS_SILENT), data)?;
    *sb.owner.lock() = user_ns;
    let d = Dentry::new_root(&sb, root);
    attach(sb, d, target, flags)
}

/// May a process in user namespace `user_ns` mount proc: of a PID namespace of its own,
/// and only if there is a whole one in sight already, with nothing locked over parts of it
/// that a new one would show (Linux's mount_too_revealing).
fn may_mount_proc(user_ns: &userns::Ns) -> bool {
    let Some(pid_ns) = crate::pidns::current() else { return false };
    if !userns::same(&pid_ns.owner, user_ns) { return false; }
    let all = in_ns(current_ino());
    all.iter().any(|m| m.sb.magic == super::procfs::PROC_MAGIC && m.root.is_root() && !m.has(MS_RDONLY)
        && !all.iter().any(|c| c.is_on(m) && c.locked.load(Ordering::Relaxed)))
}

fn source_path(source: &str) -> Result<Path> {
    if source.is_empty() { return Err(ENOENT); }
    super::namei::lookup_path(&super::current_root(), &super::current_cwd(), source, super::namei::FOLLOW)
}

/// MS_REMOUNT | MS_BIND changes this mount's flags; without MS_BIND, its filesystem's
/// too.
fn remount(target: &Path, flags: u64) -> Result<()> {
    if !target.is_mount_root() { return Err(EINVAL); }
    let (m, new) = (&target.mnt, flags & MNT_FLAGS);
    if m.locked_flags.load(Ordering::Relaxed) & !new != 0 { return Err(EPERM); }
    if flags & MS_BIND == 0 {
        let sb = &m.sb;
        let owner = sb.owner.lock().clone();
        if !userns::current_capable(&owner, crate::cred::CAP_SYS_ADMIN) { return Err(EPERM); }
        sb.fs.remount(sb, flags & !(MS_REC | MS_SILENT))?;
        let keep = sb.flags.load(Ordering::Relaxed) & !MS_RDONLY;
        sb.flags.store(keep | (flags & MS_RDONLY), Ordering::Relaxed);
    }
    m.flags.store(new, Ordering::Relaxed);
    Ok(())
}

/// A directory goes on a directory, a file on a file, and the target still has a name.
fn check_target(src: &Path, target: &Path) -> Result<()> {
    if target.inode().is_dir() != src.inode().is_dir() { return Err(ENOTDIR); }
    if !target.dentry.is_hashed() && !target.dentry.is_root() { return Err(ENOENT); }
    Ok(())
}

/// The file or subtree at `src` appears at `target` too; `recursive`: with what is
/// mounted in it. A /proc/<pid>/ns file, which is in no mount namespace, can be bound to
/// keep what it stands for (`ip netns add`).
fn bind_locked(src: &Path, target: &Path, recursive: bool) -> Result<()> {
    if !(ours(&src.mnt) || super::procfs::is_bindable_ns(&src.inode())) || src.mnt.unbindable.load(Ordering::Relaxed) { return Err(EINVAL); }
    check_target(src, target)?;
    // Without what is mounted there, a locked mount would show what it hides.
    let hides = |m: &Arc<Mount>| m.locked.load(Ordering::Relaxed) && m.attached_at().is_some_and(|p| Arc::ptr_eq(&p.mnt, &src.mnt) && super::namei::is_ancestor(&src.dentry, &p.dentry));
    let ns = target.mnt.ns.load(Ordering::Relaxed);
    if !recursive && in_ns(ns).iter().any(hides) { return Err(EINVAL); }
    if recursive && subtree(&src.mnt).iter().skip(1).any(|m| {
        m.locked.load(Ordering::Relaxed) && m.unbindable.load(Ordering::Relaxed) && Path { mnt: m.clone(), dentry: m.root.clone() }.is_under(src)
    }) { return Err(EPERM); }
    let tree = copy_tree(src, recursive, true);
    if in_ns(ns).len() + tree.len() > MOUNT_MAX { return Err(ENOSPC); }
    for (i, (_, new, at)) in tree.into_iter().enumerate() {
        if i == 0 { new.locked.store(false, Ordering::Relaxed); }
        publish(&new, Some(at.unwrap_or_else(|| target.clone())), ns);
    }
    Ok(())
}

/// Mount an existing superblock (made by the kernel itself, e.g. /disk at boot) on
/// `target`.
pub fn mount_sb(sb: Arc<SuperBlock>, root: InodeRef, target: &Path, flags: u64) -> Result<()> {
    let _ns = NAMESPACE.lock();
    if !target.inode().is_dir() { return Err(ENOTDIR); }
    let d = Dentry::new_root(&sb, root);
    attach(sb, d, target, flags)
}

/// Bind mount made by the kernel: the subtree at `src` appears at `target` too.
pub fn bind(src: &Path, target: &Path) -> Result<()> {
    let _ns = NAMESPACE.lock();
    bind_locked(src, target, false)
}

/// Filesystems on block devices that were ever attached and may still be in use.
static ON_DEVICES: SpinLockNoIrq<Vec<Weak<SuperBlock>>> = SpinLockNoIrq::new(Vec::new());

fn attach(sb: Arc<SuperBlock>, root: DentryRef, target: &Path, flags: u64) -> Result<()> {
    if !target.dentry.is_hashed() && !target.dentry.is_root() { return Err(ENOENT); }
    if super::major(sb.dev) != 0 { ON_DEVICES.lock().push(Arc::downgrade(&sb)); }
    publish(&new_mount(sb, root, flags), Some(target.clone()), target.mnt.ns.load(Ordering::Relaxed));
    Ok(())
}

/// Unmount the filesystem whose root is `target`. Busy (EBUSY) while anything uses it
/// (an open file, a cwd, a mount on it), unless MNT_DETACH: then it leaves the tree now,
/// with everything mounted on it, and goes away when the last user does.
pub fn do_umount(target: Path, flags: u64) -> Result<()> {
    let _ns = NAMESPACE.lock();
    if !target.is_mount_root() { return Err(EINVAL); }
    let m = target.mnt.clone();
    drop(target);
    if !ours(&m) || m.locked.load(Ordering::Relaxed) { return Err(EINVAL); }
    if m.attached_at().is_none() { return Err(EBUSY); } // the root
    // References: the table's and our `m`; what is mounted on it has one too.
    if flags & MNT_DETACH == 0 && Arc::strong_count(&m) > 2 { return Err(EBUSY); }
    let list = subtree(&m);
    drop(m);
    detach(list, flags)
}

/// Sync every filesystem (sync(2), shutdown).
pub fn sync_all() -> Result<()> {
    let mut seen: Vec<*const SuperBlock> = Vec::new();
    let mut res = Ok(());
    for m in mounts() {
        let p = Arc::as_ptr(&m.sb);
        if seen.contains(&p) { continue; }
        seen.push(p);
        if let Err(e) = m.sb.sync(true) { res = Err(e); }
    }
    res
}

/// Clean shutdown: write everything back and unmount every filesystem (innermost
/// first) so each is marked clean on disk. Busy ones are synced and left mounted.
pub fn shutdown() {
    let _ = sync_all();
    loop {
        // Of every namespace; the initial one's root stays.
        let root = root_path().mnt;
        let victims: Vec<Arc<Mount>> = mounts().into_iter().rev().filter(|m| !Arc::ptr_eq(m, &root)).collect();
        let mut progress = false;
        for m in victims {
            let _ns = NAMESPACE.lock();
            if m.ns.load(Ordering::Relaxed) == 0 { continue; } // went with another
            let list = subtree(&m);
            drop(m);
            if detach(list, MNT_FORCE).is_ok() { progress = true; }
        }
        if !progress || mounts().len() <= 1 { break; }
    }
    // Filesystems still in use (detached but referenced) were synced by do_umount;
    // finish the ones that are now unused. Then every disk's cache to the media.
    let _ = sync_all();
    crate::block::flush_all();
}

// ---------------- names ----------------

/// The path of `p` as seen from `root` (getcwd, /proc/<pid>/fd, /proc/mounts).
/// Deleted entries get " (deleted)", like Linux; something outside `root` is shown
/// from its own filesystem root.
pub fn d_path(p: &Path, root: &Path) -> String { path_from(p, root).0 }

/// `d_path`, and whether `p` is below `root` at all.
pub fn path_from(p: &Path, root: &Path) -> (String, bool) {
    let mut below = false;
    let mut parts: Vec<String> = Vec::new();
    let mut mnt = p.mnt.clone();
    let mut d = p.dentry.clone();
    let deleted = !d.is_hashed() && !d.is_root();
    // A file on an internal mount (a pipe, a socket): "pipe:[123]", "socket:[456]".
    if p.mnt.attached_at().is_none() && !Arc::ptr_eq(&p.mnt, &root.mnt) && !Arc::ptr_eq(&p.dentry, &p.mnt.root) {
        let kind = match p.mnt.sb.fs_type { "pipefs" => Some("pipe"), "sockfs" => Some("socket"), _ => None };
        if let (Some(kind), Some(i)) = (kind, p.dentry.inode()) {
            return (alloc::format!("{}:[{}]", kind, i.ino), false);
        }
    }
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 4096 { break; }
        if Arc::ptr_eq(&d, &root.dentry) && Arc::ptr_eq(&mnt, &root.mnt) { below = true; break; }
        if Arc::ptr_eq(&d, &mnt.root) {
            match mnt.attached_at() {
                Some(at) => { mnt = at.mnt; d = at.dentry; continue; }
                None => {
                    // An internal mount (pipe, socket): "pipe:[123]".
                    if parts.is_empty() && !Arc::ptr_eq(&mnt, &root.mnt) {
                        if let Some(name) = d.inode().map(|i| alloc::format!("{}:[{}]", mnt.sb.fs_type, i.ino)) { return (name, false); }
                    }
                    break;
                }
            }
        }
        match d.parent() {
            Some(parent) => { parts.push(d.name()); d = parent; }
            None => break,
        }
    }
    let mut s = String::new();
    for part in parts.iter().rev() { s.push('/'); s.push_str(part); }
    if s.is_empty() { s.push('/'); }
    if deleted { s.push_str(" (deleted)"); }
    (s, below)
}

/// `s` as a field of /proc/<pid>/mounts: white space and backslashes in octal.
fn field(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\\') { o += &alloc::format!("\\{:03o}", c as u32); } else { o.push(c); }
    }
    o
}

/// /proc/<pid>/mounts, or with `info` /proc/<pid>/mountinfo, for a process in namespace
/// `ino` whose root is `root`: the mounts it can reach.
pub fn show(ino: u64, root: &Path, info: bool) -> String {
    let mut s = String::new();
    for m in in_ns(ino) {
        let (at, below) = path_from(&Path { mnt: m.clone(), dentry: m.root.clone() }, root);
        if !below { continue; }
        let at = field(&at);
        let mut opts = String::from(if m.has(MS_RDONLY) || !info && m.sb.read_only() { "ro" } else { "rw" });
        for (f, name) in [(MS_NOSUID, ",nosuid"), (MS_NODEV, ",nodev"), (MS_NOEXEC, ",noexec")] { if m.has(f) { opts += name; } }
        let source = if m.sb.source.is_empty() { String::from("none") } else { field(&m.sb.source) };
        if !info { s += &alloc::format!("{} {} {} {} 0 0\n", source, at, m.sb.fs_type, opts); continue; }
        // What of the filesystem is mounted there, by its path in it.
        let mut parts = Vec::new();
        let mut d = m.root.clone();
        while let Some(p) = d.parent() { parts.push(d.name()); d = p; }
        let part: String = if parts.is_empty() { String::from("/") } else { parts.iter().rev().flat_map(|n| ["/", n.as_str()]).collect() };
        // 0, the id of no mount, as the parent of the root.
        let parent = m.attached_at().map_or(0, |p| p.mnt.id);
        s += &alloc::format!("{} {} {}:{} {} {} {} - {} {} {}\n", m.id, parent, super::major(m.sb.dev), super::minor(m.sb.dev), field(&part), at, opts,
            m.sb.fs_type, source, if m.sb.read_only() { "ro" } else { "rw" });
    }
    s
}

// ---------------- deferred inode eviction ----------------

static DEFERRED: SpinLockNoIrq<Vec<Box<dyn FnOnce() + Send>>> = SpinLockNoIrq::new(Vec::new());
static DEFER_WORK: spin::Once<crate::workqueue::Work> = spin::Once::new();

/// Run `work` (freeing an evicted inode's storage) now if we may sleep, else from a
/// worker thread soon.
pub fn run_or_defer(work: Box<dyn FnOnce() + Send>) {
    // Under a spinlock (e.g. the last reference dropped under SCHED): defer. Otherwise
    // run it now: a task can sleep, and before the scheduler starts, boot code runs
    // alone and does its I/O synchronously anyway.
    if !crate::sync::percpu::in_atomic() { work(); return; }
    DEFERRED.lock().push(work);
    let w = DEFER_WORK.call_once(|| crate::workqueue::Work::new("vfs-evict", run_deferred));
    w.queue();
}

/// Run whatever eviction work is pending (also called by sync so nothing is left).
pub fn run_deferred() {
    loop {
        let batch = core::mem::take(&mut *DEFERRED.lock());
        if batch.is_empty() { return; }
        for w in batch { w(); }
    }
}
