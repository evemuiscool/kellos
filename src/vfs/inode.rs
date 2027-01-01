//! Inodes: one in-memory object per file, shared by every name (dentry) and open file
//! that refers to it. A filesystem keeps at most one `Inode` per inode number
//! (`SuperBlock::iget`), so hard links share attributes and page cache.
//!
//! Lifetime: an `Inode` lives while anything holds an `Arc` to it (dentries, open
//! files, a tmpfs directory entry, the exec loader). When the last reference goes,
//! `InodeOps::evict` runs: a filesystem frees an unlinked inode's storage there, which
//! is how unlink-while-open works (the data lives until the last close).
use super::pagecache::AddressSpace;
use super::{Result, SuperBlock, Stat, Timespec};
use crate::sync::{Mutex, SpinLockNoIrq};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use core::any::Any;

pub type InodeRef = Arc<Inode>;

/// Attributes, kept in memory and written to the filesystem by `InodeOps::write_inode`.
#[derive(Clone, Debug, Default)]
pub struct InodeMeta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
    pub size: u64,
    /// 512-byte units allocated (st_blocks).
    pub blocks: u64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
    /// Device number of a character/block device node.
    pub rdev: u64,
}

/// A change requested through chmod/chown/truncate/utimensat.
#[derive(Clone, Debug, Default)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<Timespec>,
    pub mtime: Option<Timespec>,
}

/// What a symlink resolves to.
pub enum Link {
    /// An ordinary symlink: a path, resolved relative to the link's directory.
    Path(String),
    /// A "magic" link (/proc/<pid>/fd/N, /proc/<pid>/exe, /proc/<pid>/cwd): straight to
    /// an existing path.
    Jump(super::Path),
}

/// Per-filesystem inode operations. Directory operations take the directory inode
/// (locked by the VFS: `dir.lock`), and the dentry cache is updated by the VFS after
/// they succeed. Defaults are what a filesystem without the operation should answer.
#[allow(unused_variables)]
pub trait InodeOps: Send + Sync + 'static {
    /// Find `name` in directory `dir`. `Ok(None)`: no such entry (cached negatively).
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> { Err(ENOTDIR) }
    /// Is what the dentry cache holds for `name` (None: that there is no such file) still
    /// right? For filesystems others change too. Asked with or without the directory locked.
    fn revalidate(&self, dir: &InodeRef, name: &str, cached: Option<&InodeRef>) -> Result<bool> { Ok(true) }
    /// Create a regular file.
    fn create(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> { Err(EPERM) }
    fn mkdir(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> { Err(EPERM) }
    /// Remove the empty directory `victim` (the VFS checked it is a directory).
    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> { Err(EPERM) }
    /// Remove the name `name` of the non-directory `victim`. Its storage stays until the
    /// last reference to the inode is gone (`evict`).
    fn unlink(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> { Err(EPERM) }
    /// A new name for `target` (a hard link).
    fn link(&self, dir: &InodeRef, name: &str, target: &InodeRef) -> Result<()> { Err(EPERM) }
    fn symlink(&self, dir: &InodeRef, name: &str, target: &str) -> Result<InodeRef> { Err(EPERM) }
    fn readlink(&self, inode: &InodeRef) -> Result<String> { Err(EINVAL) }
    /// Where a symlink points (magic links override this).
    fn get_link(&self, inode: &InodeRef) -> Result<Link> { self.readlink(inode).map(Link::Path) }
    /// Rename within this filesystem. `flags`: RENAME_NOREPLACE / RENAME_EXCHANGE (the VFS
    /// has checked the targets). A replaced target loses the name like `unlink`/`rmdir`.
    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> { Err(EPERM) }
    /// Create a device node, FIFO or socket.
    fn mknod(&self, dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> Result<InodeRef> { Err(EPERM) }
    /// Attributes for stat(). The default reports the in-memory ones.
    fn getattr(&self, inode: &InodeRef) -> Result<Stat> { Ok(inode.stat_from_meta()) }
    /// Apply attribute changes. The default updates the in-memory attributes, truncates
    /// through `truncate` and writes the inode back with `write_inode`.
    fn setattr(&self, inode: &InodeRef, attr: &SetAttr) -> Result<()> { default_setattr(inode, attr) }
    /// Change the file size (the VFS has already dropped page-cache pages past it).
    fn truncate(&self, inode: &InodeRef, size: u64) -> Result<()> { Ok(()) }
    /// Persist the in-memory attributes (size, times, mode, ...).
    fn write_inode(&self, inode: &Inode) -> Result<()> { Ok(()) }
    /// Directory listing from position `pos`: call `emit(name, ino, d_type, next_pos)`
    /// for each entry until it returns false. Positions must stay valid while entries
    /// are added and removed (getdents64 offsets).
    fn readdir(&self, dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> { Err(ENOTDIR) }
    /// The last reference is gone. Free the storage of an inode with no links left.
    /// May be called where sleeping is impossible: return work that needs I/O instead
    /// of doing it (the VFS runs it from a worker).
    fn evict(&self, inode: &Inode) -> Option<Box<dyn FnOnce() + Send>> { None }
    /// The file operations for opening this inode (regular files and directories; the
    /// VFS handles device nodes, FIFOs and sockets itself).
    fn file_ops(&self, inode: &InodeRef) -> Arc<dyn super::FileOps>;
    /// Dentries may be cached (procfs says no: its names come and go with processes).
    fn cacheable(&self) -> bool { true }
    /// The file's bytes if they are a static image (the embedded /bin programs): exec
    /// loads those without copying them through the page cache.
    fn static_data(&self) -> Option<&'static [u8]> { None }
    /// Where block `idx` (of `sb.block_size` bytes) of a regular file is on the disk:
    /// the device and its first 512-byte sector, None for a hole (swap files, swap.rs).
    fn bmap(&self, inode: &InodeRef, idx: u64) -> Result<Option<(Arc<crate::block::BlockDevice>, u64)>> { Err(EINVAL) }
    /// Files may belong to others than who makes them: someone else decides (a server).
    fn foreign_owner(&self) -> bool { false }
    /// For the filesystem to get its own type back (`downcast_ref`).
    fn as_any(&self) -> &dyn Any;
}

pub struct Inode {
    pub ino: u64,
    pub sb: Arc<SuperBlock>,
    pub meta: SpinLockNoIrq<InodeMeta>,
    /// The inode lock (Linux's i_rwsem): held across directory changes, writes and
    /// truncation of this inode. A sleeping lock: it is held across disk I/O.
    pub lock: Mutex<()>,
    pub ops: Box<dyn InodeOps>,
    /// The page cache of a regular file (or of a block device).
    pub mapping: Option<Arc<AddressSpace>>,
    /// Per-inode state of the VFS itself: the pipe of a FIFO, a socket's id.
    pub private: SpinLockNoIrq<Option<Arc<dyn Any + Send + Sync>>>,
    /// An active swap file (mm/swap.rs): writes and truncation are refused (ETXTBSY).
    pub swapfile: core::sync::atomic::AtomicBool,
}

impl Inode {
    pub fn new(sb: &Arc<SuperBlock>, ino: u64, meta: InodeMeta, ops: Box<dyn InodeOps>, mapping: Option<Arc<AddressSpace>>) -> InodeRef {
        Arc::new(Inode { ino, sb: sb.clone(), meta: SpinLockNoIrq::new(meta), lock: Mutex::new(()), ops, mapping, private: SpinLockNoIrq::new(None), swapfile: core::sync::atomic::AtomicBool::new(false) })
    }

    pub fn mode(&self) -> u32 { self.meta.lock().mode }
    pub fn size(&self) -> u64 { self.meta.lock().size }
    pub fn nlink(&self) -> u32 { self.meta.lock().nlink }
    pub fn is_dir(&self) -> bool { super::is_dir(self.mode()) }
    pub fn is_reg(&self) -> bool { super::is_reg(self.mode()) }
    pub fn is_lnk(&self) -> bool { super::is_lnk(self.mode()) }

    /// stat() from the in-memory attributes.
    pub fn stat_from_meta(&self) -> Stat {
        let m = self.meta.lock().clone();
        Stat {
            dev: self.sb.dev, ino: self.ino, nlink: m.nlink as u64, mode: m.mode, uid: m.uid, gid: m.gid,
            rdev: m.rdev, size: m.size, blksize: self.sb.block_size.max(512) as u64, blocks: m.blocks,
            atime: m.atime, mtime: m.mtime, ctime: m.ctime,
        }
    }

    /// Update mtime and ctime to now (after a write or a directory change).
    pub fn touch_mc(&self) {
        let now = Timespec::now();
        let mut m = self.meta.lock();
        m.mtime = now;
        m.ctime = now;
    }

    pub fn touch_c(&self) { self.meta.lock().ctime = Timespec::now(); }

    pub fn write_back(&self) -> Result<()> { self.ops.write_inode(self) }
}

impl Drop for Inode {
    fn drop(&mut self) {
        // Out of the inode cache first (only if the entry is still this dead inode: a
        // new one with the same number may already be there), then free the storage.
        let ino = self.ino;
        self.sb.forget_inode(ino);
        // A file that still has a name keeps its data: dirty pages are written back
        // before the inode (and its page cache) goes. An unlinked one's are dropped.
        let nlink = self.meta.lock().nlink;
        if nlink > 0 {
            if let Some(m) = self.mapping.as_ref().filter(|m| m.ndirty() > 0).cloned() {
                super::mount::run_or_defer(alloc::boxed::Box::new(move || {
                    if let Err(e) = m.writeback() {
                        crate::serial_println!("[vfs] writeback of evicted inode {} failed: {}", ino, e);
                    }
                }));
            }
        }
        if let Some(work) = self.ops.evict(self) { super::mount::run_or_defer(work); }
    }
}

/// `InodeOps::setattr` for filesystems that keep everything in `InodeMeta`.
pub fn default_setattr(inode: &InodeRef, attr: &SetAttr) -> Result<()> {
    if let Some(size) = attr.size {
        if inode.is_dir() { return Err(EISDIR); }
        super::pagecache::truncate_pages(inode, size);
        inode.ops.truncate(inode, size)?;
        inode.meta.lock().size = size;
        // A fault may have mapped a page past the new end while storage was freed.
        if let Some(m) = &inode.mapping { crate::mm::unmap_mapping_range(m, size / super::pagecache::PAGE as u64); }
    }
    {
        let mut m = inode.meta.lock();
        if let Some(mode) = attr.mode { m.mode = (m.mode & super::S_IFMT) | (mode & 0o7777); }
        if let Some(u) = attr.uid { m.uid = u; }
        if let Some(g) = attr.gid { m.gid = g; }
        if let Some(t) = attr.atime { m.atime = t; }
        if let Some(t) = attr.mtime { m.mtime = t; }
        m.ctime = Timespec::now();
        if attr.size.is_some() && attr.mtime.is_none() { m.mtime = m.ctime; }
    }
    inode.write_back()
}
