//! Superblocks, filesystem types and the mount table.
//!
//! A `SuperBlock` is one mounted filesystem instance: its device number (st_dev), its
//! `FileSystem` operations and its inode cache (inode number -> the one live `Inode`).
//! A `Mount` attaches a superblock's root dentry to a dentry (the mount point) of a
//! parent mount. A `Path` is (mount, dentry): the dentry alone doesn't say which mount
//! it was reached through, and `..` at a mount's root must go to the parent mount.
//!
//! Locks: `MOUNTS` (the table) is a SpinLockNoIrq taken alone; superblock icache
//! locks are leaves. `mount`/`umount` serialize on `NAMESPACE` (a sleeping lock held
//! across syncing a filesystem being unmounted).
use super::dentry::{self, Dentry, DentryRef};
use super::{InodeRef, Result, StatFs};
use crate::sync::{Mutex, SpinLockNoIrq};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const MS_RDONLY: u64 = 1;
pub const MS_NOSUID: u64 = 2;
pub const MS_NODEV: u64 = 4;
pub const MS_NOEXEC: u64 = 8;
pub const MS_REMOUNT: u64 = 32;
pub const MS_BIND: u64 = 4096;
pub const MNT_FORCE: u64 = 1;
pub const MNT_DETACH: u64 = 2;

/// A filesystem type: creates superblocks (mount).
pub trait FileSystemType: Send + Sync {
    fn name(&self) -> &'static str;
    /// Make a new instance. `source` is the device (or a name, for virtual filesystems).
    /// Returns the superblock and its root inode.
    fn mount(&self, source: &str, flags: u64, data: &str) -> Result<(Arc<SuperBlock>, InodeRef)>;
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
    pub casefold: core::sync::atomic::AtomicBool,
}

impl SuperBlock {
    pub fn new(dev: u64, fs_type: &'static str, magic: u64, block_size: u32, flags: u64, source: &str, fs: Box<dyn FileSystem>) -> Arc<SuperBlock> {
        Arc::new(SuperBlock {
            dev, fs_type, magic, block_size, flags: AtomicU64::new(flags), source: String::from(source), fs,
            icache: SpinLockNoIrq::new(BTreeMap::new()), rename_lock: Mutex::new(()), mounts: AtomicU32::new(0),
            casefold: core::sync::atomic::AtomicBool::new(false),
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
    /// The mount we sit in, and the dentry of it we cover (None: the root mount, and
    /// internal mounts like pipefs that are never in the tree).
    pub parent: Option<Arc<Mount>>,
    pub mountpoint: Option<DentryRef>,
    pub flags: AtomicU64,
}

/// A location in the tree: which mount, which dentry in it.
#[derive(Clone)]
pub struct Path { pub mnt: Arc<Mount>, pub dentry: DentryRef }

impl Path {
    /// The inode (paths given out by lookups are always positive).
    pub fn inode(&self) -> InodeRef { self.dentry.inode().expect("negative dentry in a path") }
    pub fn same(&self, o: &Path) -> bool { Arc::ptr_eq(&self.mnt, &o.mnt) && Arc::ptr_eq(&self.dentry, &o.dentry) }
    pub fn is_mount_root(&self) -> bool { Arc::ptr_eq(&self.dentry, &self.mnt.root) }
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

fn new_mount(sb: Arc<SuperBlock>, root: DentryRef, parent: Option<Arc<Mount>>, mountpoint: Option<DentryRef>, flags: u64) -> Arc<Mount> {
    sb.mounts.fetch_add(1, Ordering::Relaxed);
    Arc::new(Mount { id: NEXT_MNT_ID.fetch_add(1, Ordering::Relaxed), sb, root, parent, mountpoint, flags: AtomicU64::new(flags) })
}

/// Make `sb` (with root inode `root`) the root of the namespace. Once, at boot.
pub fn set_root(sb: Arc<SuperBlock>, root: InodeRef) {
    let d = Dentry::new_root(&sb, root);
    let m = new_mount(sb, d, None, None, 0);
    MOUNTS.lock().push(m.clone());
    ROOT.call_once(|| m);
}

/// A mount outside the tree (pipefs, sockfs): files live on it, nothing can reach it
/// by name.
pub fn kern_mount(sb: Arc<SuperBlock>, root: InodeRef) -> Arc<Mount> {
    let d = Dentry::new_root(&sb, root);
    new_mount(sb, d, None, None, 0)
}

/// The mount on top of `dentry` in `mnt`, if any (the most recent, if stacked).
pub fn lookup_mnt(mnt: &Arc<Mount>, dentry: &DentryRef) -> Option<Arc<Mount>> {
    if !dentry.is_mountpoint() { return None; }
    MOUNTS.lock().iter().rev().find(|m| {
        m.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, mnt)) && m.mountpoint.as_ref().is_some_and(|d| Arc::ptr_eq(d, dentry))
    }).cloned()
}

/// Every mount in the tree, in mount order.
pub fn mounts() -> Vec<Arc<Mount>> { MOUNTS.lock().clone() }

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

/// Mount filesystem type `fstype` from `source` on `target` (a directory).
pub fn do_mount(source: &str, target: &Path, fstype: &str, flags: u64, data: &str) -> Result<Arc<Mount>> {
    let _ns = NAMESPACE.lock();
    if flags & MS_REMOUNT != 0 {
        if !target.is_mount_root() { return Err(EINVAL); }
        let sb = &target.mnt.sb;
        sb.fs.remount(sb, flags)?;
        let keep = sb.flags.load(Ordering::Relaxed) & !MS_RDONLY;
        sb.flags.store(keep | (flags & MS_RDONLY), Ordering::Relaxed);
        target.mnt.flags.store(flags & !MS_REMOUNT, Ordering::Relaxed);
        return Ok(target.mnt.clone());
    }
    if flags & MS_BIND != 0 {
        // A bind mount: the subtree at `source` (a path) appears at `target` too.
        let src = super::namei::lookup_path(&super::current_root(), &super::current_cwd(), source, super::namei::FOLLOW)?;
        if !target.inode().is_dir() || !src.inode().is_dir() { return Err(ENOTDIR); }
        return attach(src.mnt.sb.clone(), src.dentry.clone(), target, flags);
    }
    if !target.inode().is_dir() { return Err(ENOTDIR); }
    let t = find_fs(fstype).ok_or(ENODEV)?;
    let (sb, root) = t.mount(source, flags, data)?;
    let d = Dentry::new_root(&sb, root);
    attach(sb, d, target, flags)
}

/// Mount an existing superblock (made by the kernel itself, e.g. /disk at boot) on
/// `target`.
pub fn mount_sb(sb: Arc<SuperBlock>, root: InodeRef, target: &Path, flags: u64) -> Result<Arc<Mount>> {
    let _ns = NAMESPACE.lock();
    if !target.inode().is_dir() { return Err(ENOTDIR); }
    let d = Dentry::new_root(&sb, root);
    attach(sb, d, target, flags)
}

/// Bind mount made by the kernel: the subtree at `src` appears at `target` too.
pub fn bind(src: &Path, target: &Path) -> Result<Arc<Mount>> {
    let _ns = NAMESPACE.lock();
    if !target.inode().is_dir() || !src.inode().is_dir() { return Err(ENOTDIR); }
    attach(src.mnt.sb.clone(), src.dentry.clone(), target, 0)
}

fn attach(sb: Arc<SuperBlock>, root: DentryRef, target: &Path, flags: u64) -> Result<Arc<Mount>> {
    if !target.dentry.is_hashed() && !target.dentry.is_root() { return Err(ENOENT); }
    let m = new_mount(sb, root, Some(target.mnt.clone()), Some(target.dentry.clone()), flags);
    target.dentry.mounted.fetch_add(1, Ordering::Relaxed);
    MOUNTS.lock().push(m.clone());
    Ok(m)
}

/// Unmount the filesystem whose root is `target`. Busy (EBUSY) while anything uses it
/// (an open file, a cwd, a mount on it), unless MNT_DETACH: then it leaves the tree now
/// and goes away when the last user does.
pub fn do_umount(target: Path, flags: u64) -> Result<()> {
    let _ns = NAMESPACE.lock();
    if !target.is_mount_root() { return Err(EINVAL); }
    let m = target.mnt.clone();
    drop(target);
    if m.parent.is_none() { return Err(EBUSY); } // the root
    let detach = flags & MNT_DETACH != 0;
    {
        let mut t = MOUNTS.lock();
        let Some(pos) = t.iter().position(|x| Arc::ptr_eq(x, &m)) else { return Err(EINVAL) };
        let has_children = t.iter().any(|x| x.parent.as_ref().is_some_and(|p| Arc::ptr_eq(p, &m)));
        // References: the table's and our `m`.
        if !detach && (has_children || Arc::strong_count(&m) > 2) { return Err(EBUSY); }
        t.remove(pos);
    }
    if let Some(d) = &m.mountpoint { d.mounted.fetch_sub(1, Ordering::Relaxed); }
    let sb = m.sb.clone();
    let last = sb.mounts.fetch_sub(1, Ordering::Relaxed) == 1;
    if last {
        let r = sb.sync(true);
        dentry::purge_sb(&sb);
        // Detached but still in use: synced now, finished when the last user lets go
        // (except at shutdown, MNT_FORCE: nothing runs after it).
        let in_use = Arc::strong_count(&m) > 1;
        drop(m);
        r?;
        if !in_use || flags & MNT_FORCE != 0 { sb.fs.umount(&sb)?; }
    }
    Ok(())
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
        let victims: Vec<Arc<Mount>> = mounts().into_iter().rev().filter(|m| m.parent.is_some()).collect();
        let mut progress = false;
        for m in victims {
            let p = Path { dentry: m.root.clone(), mnt: m };
            if do_umount(p, MNT_DETACH | MNT_FORCE).is_ok() { progress = true; }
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
pub fn d_path(p: &Path, root: &Path) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut mnt = p.mnt.clone();
    let mut d = p.dentry.clone();
    let deleted = !d.is_hashed() && !d.is_root();
    // A file on an internal mount (a pipe, a socket): "pipe:[123]", "socket:[456]".
    if p.mnt.parent.is_none() && !Arc::ptr_eq(&p.mnt, &root.mnt) && !Arc::ptr_eq(&p.dentry, &p.mnt.root) {
        let kind = match p.mnt.sb.fs_type { "pipefs" => Some("pipe"), "sockfs" => Some("socket"), _ => None };
        if let (Some(kind), Some(i)) = (kind, p.dentry.inode()) {
            return alloc::format!("{}:[{}]", kind, i.ino);
        }
    }
    let mut guard = 0;
    loop {
        guard += 1;
        if guard > 4096 { break; }
        if Arc::ptr_eq(&d, &root.dentry) && Arc::ptr_eq(&mnt, &root.mnt) { break; }
        if Arc::ptr_eq(&d, &mnt.root) {
            match (&mnt.parent, &mnt.mountpoint) {
                (Some(pm), Some(mp)) => { let (pm, mp) = (pm.clone(), mp.clone()); mnt = pm; d = mp; continue; }
                _ => {
                    // An internal mount (pipe, socket): "pipe:[123]".
                    if parts.is_empty() && !Arc::ptr_eq(&mnt, &root.mnt) {
                        if let Some(name) = d.inode().map(|i| alloc::format!("{}:[{}]", mnt.sb.fs_type, i.ino)) { return name; }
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
