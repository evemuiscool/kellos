//! tmpfs (also registered as "ramfs"): a filesystem in memory. Directories are maps
//! in the inode; file data lives only in the page cache (pages of a tmpfs file are
//! never written back or reclaimed: they *are* the file).
//!
//! The embedded programs in /bin are tmpfs files backed by the kernel image: until a
//! program is written to, its pages are read from the image (clean, reclaimable) and
//! exec loads it straight from there with no copy at all. The first write or truncate
//! "materializes" it into ordinary tmpfs pages.
//!
//! Directory positions for getdents64: 0 is ".", 1 is "..", every entry gets a cookie
//! (2, 3, ...) when it is added and keeps it; deleting entries never moves the others.
use super::file::{generic_file_mmap, generic_file_read, generic_file_write, DirFile, File, FileOps, SnapshotFile};
use super::inode::{InodeMeta, InodeOps};
use super::pagecache::{AddressSpace, AddressSpaceOps, PAGE};
use super::{FileSystem, FileSystemType, Inode, InodeRef, Result, StatFs, SuperBlock, Timespec};
use super::{S_IFDIR, S_IFLNK, S_IFMT, S_IFREG};
use crate::sync::SpinLockNoIrq;
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const TMPFS_MAGIC: u64 = 0x0102_1994;

struct Dir {
    entries: BTreeMap<String, (u64, InodeRef)>,
    by_cookie: BTreeMap<u64, String>,
    next_cookie: u64,
    /// Inode number of the parent (for ".." in listings).
    parent_ino: u64,
}

type StaticSrc = Arc<SpinLockNoIrq<Option<&'static [u8]>>>;

enum Node {
    Dir(SpinLockNoIrq<Dir>),
    File(StaticSrc),
    Symlink(String),
    /// Device nodes, FIFOs, sockets: the VFS gives them their file operations.
    Special,
    /// Contents generated when opened (/etc/resolv.conf).
    Generated(fn() -> Vec<u8>),
}

struct TmpOps { node: Node, fs: Arc<TmpfsState> }

struct TmpfsState { next_ino: AtomicU64 }

/// Page-cache operations of a tmpfs file.
struct TmpAops(StaticSrc);

impl AddressSpaceOps for TmpAops {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let src = *self.0.lock();
        for (i, b) in bufs.iter_mut().enumerate() {
            b.fill(0);
            if let Some(s) = src {
                let off = ((start + i as u64) as usize).saturating_mul(PAGE);
                if off < s.len() {
                    let n = (s.len() - off).min(PAGE);
                    b[..n].copy_from_slice(&s[off..off + n]);
                }
            }
        }
        Ok(())
    }
    /// Only while the file still matches the kernel image can pages be dropped.
    fn backed(&self) -> bool { self.0.lock().is_some() }
}

fn ops_of(i: &Inode) -> &TmpOps {
    i.ops.as_any().downcast_ref::<TmpOps>().expect("not a tmpfs inode")
}

fn dir_of(i: &Inode) -> Result<&SpinLockNoIrq<Dir>> {
    match &ops_of(i).node { Node::Dir(d) => Ok(d), _ => Err(ENOTDIR) }
}

fn new_inode(sb: &Arc<SuperBlock>, fs: &Arc<TmpfsState>, mode: u32, rdev: u64, node: Node, parent_ino: u64) -> InodeRef {
    let ino = fs.next_ino.fetch_add(1, Ordering::Relaxed);
    let now = Timespec::now();
    let (nlink, size) = match &node {
        Node::Dir(_) => (2, 0),
        Node::Symlink(t) => (1, t.len() as u64),
        Node::File(s) => (1, s.lock().map(|s| s.len() as u64).unwrap_or(0)),
        _ => (1, 0),
    };
    let node = match node {
        Node::Dir(d) => { d.lock().parent_ino = parent_ino; Node::Dir(d) }
        n => n,
    };
    let mapping = match &node {
        Node::File(src) => Some(AddressSpace::new(sb, Box::new(TmpAops(src.clone())))),
        _ => None,
    };
    let meta = InodeMeta { mode, nlink, size, blocks: size.div_ceil(512), atime: now, mtime: now, ctime: now, rdev, ..Default::default() };
    let i = Inode::new(sb, ino, meta, Box::new(TmpOps { node, fs: fs.clone() }), mapping);
    sb.iadd(&i);
    i
}

fn empty_dir() -> Node {
    Node::Dir(SpinLockNoIrq::new(Dir { entries: BTreeMap::new(), by_cookie: BTreeMap::new(), next_cookie: 2, parent_ino: 0 }))
}

fn insert(dir: &Inode, name: &str, child: InodeRef) -> Result<()> {
    if name.is_empty() || name.len() > 255 { return Err(if name.is_empty() { ENOENT } else { ENAMETOOLONG }); }
    let mut d = dir_of(dir)?.lock();
    if d.entries.contains_key(name) { return Err(EEXIST); }
    let c = d.next_cookie;
    d.next_cookie += 1;
    d.entries.insert(String::from(name), (c, child));
    d.by_cookie.insert(c, String::from(name));
    Ok(())
}

fn remove(dir: &Inode, name: &str) -> Result<InodeRef> {
    let mut d = dir_of(dir)?.lock();
    let (c, i) = d.entries.remove(name).ok_or(ENOENT)?;
    d.by_cookie.remove(&c);
    Ok(i)
}

fn add_child(dir: &InodeRef, name: &str, mode: u32, rdev: u64, node: Node) -> Result<InodeRef> {
    let o = ops_of(dir);
    let i = new_inode(&dir.sb, &o.fs, mode, rdev, node, dir.ino);
    insert(dir, name, i.clone())?;
    if super::is_dir(mode) { dir.meta.lock().nlink += 1; }
    dir.touch_mc();
    Ok(i)
}

/// Turn a file still backed by the kernel image into ordinary tmpfs pages (before it
/// is modified).
fn materialize(inode: &InodeRef) -> Result<()> {
    let Node::File(src) = &ops_of(inode).node else { return Ok(()) };
    if src.lock().is_none() { return Ok(()); }
    let m = inode.mapping.as_ref().unwrap();
    let pages: Vec<_> = (0..inode.size().div_ceil(PAGE as u64)).map(|i| m.read_page(i, false)).collect::<Result<_>>()?;
    *src.lock() = None;
    for p in &pages {
        p.page().lock();
        m.set_dirty(p, 0xFF);
        p.page().unlock();
    }
    Ok(())
}

struct TmpFile;

impl FileOps for TmpFile {
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { generic_file_read(f, buf, pos) }
    fn write(&self, f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> {
        let seals = seals(&f.inode);
        if seals & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 && !buf.is_empty() { return Err(EPERM); }
        if seals & F_SEAL_GROW != 0 {
            let at = if f.flags() & super::O_APPEND != 0 { f.inode.size() } else { *pos };
            if at + buf.len() as u64 > f.inode.size() { return Err(EPERM); }
        }
        materialize(&f.inode)?;
        generic_file_write(f, buf, pos)
    }
    fn mmap(&self, f: &File, vma: &mut crate::mm::Vma) -> Result<()> {
        if vma.is_shared() && seals(&f.inode) & (F_SEAL_WRITE | F_SEAL_FUTURE_WRITE) != 0 {
            if vma.flags & crate::mm::VM_WRITE != 0 { return Err(EPERM); }
            vma.flags &= !crate::mm::VM_MAYWRITE; // and no mprotect to writable later
        }
        // Writes through a shared mapping change the file: it can't stay an image.
        if vma.is_shared() && vma.flags & crate::mm::VM_MAYWRITE != 0 { materialize(&f.inode)?; }
        generic_file_mmap(f, vma)
    }
}

impl InodeOps for TmpOps {
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> {
        Ok(dir_of(dir)?.lock().entries.get(name).map(|(_, i)| i.clone()))
    }
    fn create(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        add_child(dir, name, S_IFREG | (mode & 0o7777), 0, Node::File(Arc::new(SpinLockNoIrq::new(None))))
    }
    fn mkdir(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        add_child(dir, name, S_IFDIR | (mode & 0o7777), 0, empty_dir())
    }
    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        if !dir_of(victim)?.lock().entries.is_empty() { return Err(ENOTEMPTY); }
        let gone = remove(dir, name)?;
        victim.meta.lock().nlink = 0;
        dir.meta.lock().nlink -= 1;
        dir.touch_mc();
        drop(gone);
        Ok(())
    }
    fn unlink(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let gone = remove(dir, name)?;
        { let mut m = victim.meta.lock(); m.nlink = m.nlink.saturating_sub(1); }
        victim.touch_c();
        dir.touch_mc();
        drop(gone); // the caller's reference keeps it alive until it is done
        Ok(())
    }
    fn link(&self, dir: &InodeRef, name: &str, target: &InodeRef) -> Result<()> {
        insert(dir, name, target.clone())?;
        target.meta.lock().nlink += 1;
        target.touch_c();
        dir.touch_mc();
        Ok(())
    }
    fn symlink(&self, dir: &InodeRef, name: &str, target: &str) -> Result<InodeRef> {
        add_child(dir, name, S_IFLNK | 0o777, 0, Node::Symlink(String::from(target)))
    }
    fn readlink(&self, _inode: &InodeRef) -> Result<String> {
        match &self.node { Node::Symlink(t) => Ok(t.clone()), _ => Err(EINVAL) }
    }
    fn mknod(&self, dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> Result<InodeRef> {
        let node = if mode & S_IFMT == S_IFREG { Node::File(Arc::new(SpinLockNoIrq::new(None))) } else { Node::Special };
        add_child(dir, name, mode, rdev, node)
    }
    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> {
        let src = self.lookup(odir, oname)?.ok_or(ENOENT)?;
        let src_dir = src.is_dir();
        if flags & super::namei::RENAME_EXCHANGE != 0 {
            let dst = self.lookup(ndir, nname)?.ok_or(ENOENT)?;
            let dst_dir = dst.is_dir();
            { let mut d = dir_of(odir)?.lock(); d.entries.get_mut(oname).unwrap().1 = dst.clone(); }
            { let mut d = dir_of(ndir)?.lock(); d.entries.get_mut(nname).unwrap().1 = src.clone(); }
            if !Arc::ptr_eq(odir, ndir) {
                if src_dir { dir_of(&src)?.lock().parent_ino = ndir.ino; }
                if dst_dir { dir_of(&dst)?.lock().parent_ino = odir.ino; }
                let delta = src_dir as i32 - dst_dir as i32;
                { let mut m = odir.meta.lock(); m.nlink = (m.nlink as i32 - delta) as u32; }
                { let mut m = ndir.meta.lock(); m.nlink = (m.nlink as i32 + delta) as u32; }
            }
            src.touch_c(); dst.touch_c(); odir.touch_mc(); ndir.touch_mc();
            return Ok(());
        }
        if let Some(old) = self.lookup(ndir, nname)? {
            if Arc::ptr_eq(&old, &src) { return Ok(()); }
            if old.is_dir() { self.rmdir(ndir, nname, &old)?; } else { self.unlink(ndir, nname, &old)?; }
        }
        let moved = remove(odir, oname)?;
        insert(ndir, nname, moved)?;
        if src_dir && !Arc::ptr_eq(odir, ndir) {
            dir_of(&src)?.lock().parent_ino = ndir.ino;
            odir.meta.lock().nlink -= 1;
            ndir.meta.lock().nlink += 1;
        }
        src.touch_c();
        odir.touch_mc();
        ndir.touch_mc();
        Ok(())
    }
    fn truncate(&self, inode: &InodeRef, _size: u64) -> Result<()> {
        // The VFS dropped the pages past the end; an image-backed file must stop reading
        // from the image (materialized before the pages went).
        if let Node::File(src) = &self.node { *src.lock() = None; }
        let _ = inode;
        Ok(())
    }
    fn setattr(&self, inode: &InodeRef, attr: &super::SetAttr) -> Result<()> {
        if let Some(size) = attr.size {
            let (seals, cur) = (seals(inode), inode.size());
            if (size < cur && seals & F_SEAL_SHRINK != 0) || (size > cur && seals & F_SEAL_GROW != 0) { return Err(EPERM); }
            materialize(inode)?;
        }
        super::inode::default_setattr(inode, attr)?;
        let mut m = inode.meta.lock();
        m.blocks = m.size.div_ceil(512);
        Ok(())
    }
    fn write_inode(&self, inode: &Inode) -> Result<()> {
        let mut m = inode.meta.lock();
        if super::is_reg(m.mode) { m.blocks = m.size.div_ceil(512); }
        Ok(())
    }
    fn readdir(&self, dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        let d = dir_of(dir)?;
        let parent = d.lock().parent_ino;
        let mut pos = pos;
        if pos == 0 { if !emit(".", dir.ino, 4, 1) { return Ok(()); } pos = 1; }
        if pos == 1 { if !emit("..", if parent == 0 { dir.ino } else { parent }, 4, 2) { return Ok(()); } pos = 2; }
        loop {
            // One entry at a time, without the lock while emitting (emit writes to user
            // memory, which may fault).
            let next = {
                let g = d.lock();
                g.by_cookie.range(pos..).next().map(|(&c, n)| (c, n.clone(), g.entries[n].1.clone()))
            };
            let Some((c, name, ino)) = next else { return Ok(()) };
            let t = super::dtype(ino.mode());
            if !emit(&name, ino.ino, t, c + 1) { return Ok(()); }
            pos = c + 1;
        }
    }
    fn file_ops(&self, _inode: &InodeRef) -> Arc<dyn FileOps> {
        match &self.node {
            Node::Dir(_) => Arc::new(DirFile),
            Node::Generated(g) => Arc::new(SnapshotFile(*g)),
            _ => Arc::new(TmpFile),
        }
    }
    fn static_data(&self) -> Option<&'static [u8]> {
        match &self.node { Node::File(s) => *s.lock(), _ => None }
    }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

struct TmpfsSb;

impl FileSystem for TmpfsSb {
    fn statfs(&self, sb: &SuperBlock) -> Result<StatFs> {
        let f = crate::frame::stats();
        let files = sb.inodes().len() as u64;
        Ok(StatFs { fs_type: TMPFS_MAGIC, bsize: 4096, blocks: f.total_frames, bfree: f.free_frames, bavail: f.free_frames,
                    files: files + 1_000_000, ffree: 1_000_000, namelen: 255, flags: 0 })
    }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

pub struct TmpfsType(pub &'static str);

impl FileSystemType for TmpfsType {
    fn name(&self) -> &'static str { self.0 }
    fn mount(&self, source: &str, flags: u64, data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        // mode=NNNN (octal) sets the root directory's permissions.
        let mode = data.split(',').find_map(|o| o.strip_prefix("mode=")).and_then(|m| u32::from_str_radix(m, 8).ok()).unwrap_or(0o1777);
        let (sb, root) = new_instance(source, flags, mode);
        // The root directory belongs to whoever mounts it.
        crate::cred::with_current_cred(|c, _| { let mut m = root.meta.lock(); m.uid = c.fsuid; m.gid = c.fsgid; });
        Ok((sb, root))
    }
}

/// A fresh tmpfs: (superblock, root directory).
pub fn new_instance(source: &str, flags: u64, mode: u32) -> (Arc<SuperBlock>, InodeRef) {
    let sb = SuperBlock::new(super::mount::anon_dev(), "tmpfs", TMPFS_MAGIC, 4096, flags, source, Box::new(TmpfsSb));
    let fs = Arc::new(TmpfsState { next_ino: AtomicU64::new(1) });
    let root = new_inode(&sb, &fs, S_IFDIR | (mode & 0o7777), 0, empty_dir(), 0);
    (sb, root)
}

// ---------------- building trees at boot ----------------

/// `dir/name` as a new directory (or the existing one).
pub fn add_dir(dir: &InodeRef, name: &str, mode: u32) -> InodeRef {
    if let Ok(Some(i)) = ops_of(dir).lookup(dir, name) { return i; }
    add_child(dir, name, S_IFDIR | mode, 0, empty_dir()).expect("tmpfs add_dir")
}

/// A file whose contents are `data` in the kernel image (no copy until written).
pub fn add_static(dir: &InodeRef, name: &str, mode: u32, data: &'static [u8]) -> InodeRef {
    add_child(dir, name, S_IFREG | mode, 0, Node::File(Arc::new(SpinLockNoIrq::new(Some(data))))).expect("tmpfs add_static")
}

/// A file generated each time it is opened.
pub fn add_generated(dir: &InodeRef, name: &str, mode: u32, g: fn() -> Vec<u8>) -> InodeRef {
    add_child(dir, name, S_IFREG | mode, 0, Node::Generated(g)).expect("tmpfs add_generated")
}

pub fn add_symlink(dir: &InodeRef, name: &str, target: &str) -> InodeRef {
    add_child(dir, name, S_IFLNK | 0o777, 0, Node::Symlink(String::from(target))).expect("tmpfs add_symlink")
}

/// A device node, FIFO or socket.
pub fn add_node(dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> InodeRef {
    add_child(dir, name, mode, rdev, Node::Special).expect("tmpfs add_node")
}

// ---------------- memfd seals ----------------

pub const F_SEAL_SEAL: u32 = 1;
pub const F_SEAL_SHRINK: u32 = 2;
pub const F_SEAL_GROW: u32 = 4;
pub const F_SEAL_WRITE: u32 = 8;
pub const F_SEAL_FUTURE_WRITE: u32 = 0x10;
const ALL_SEALS: u32 = F_SEAL_SEAL | F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_WRITE | F_SEAL_FUTURE_WRITE;

/// A memfd's seals, kept in its inode's `private`.
struct Seals(core::sync::atomic::AtomicU32);

fn seal_state(i: &Inode) -> Option<Arc<dyn core::any::Any + Send + Sync>> {
    i.private.lock().clone().filter(|p| p.is::<Seals>())
}

/// The seals on a tmpfs file (0 for anything but a memfd).
fn seals(i: &Inode) -> u32 {
    seal_state(i).map(|p| p.downcast_ref::<Seals>().unwrap().0.load(core::sync::atomic::Ordering::Acquire)).unwrap_or(0)
}

/// fcntl F_GET_SEALS: EINVAL for files that aren't memfds.
pub fn get_seals(i: &Inode) -> Result<u32> {
    seal_state(i).map(|p| p.downcast_ref::<Seals>().unwrap().0.load(core::sync::atomic::Ordering::Acquire)).ok_or(EINVAL)
}

/// fcntl F_ADD_SEALS. `writable`: the file was opened for writing (required). Adding
/// F_SEAL_WRITE while writable shared mappings exist should fail with EBUSY; that isn't
/// checked (F_SEAL_FUTURE_WRITE, which leaves them be, is what programs use).
pub fn add_seals(i: &Inode, add: u32, writable: bool) -> Result<()> {
    let st = seal_state(i).ok_or(EINVAL)?;
    if add & !ALL_SEALS != 0 { return Err(EINVAL); }
    if !writable { return Err(EPERM); }
    let s = &st.downcast_ref::<Seals>().unwrap().0;
    let mut cur = s.load(core::sync::atomic::Ordering::Acquire);
    loop {
        if cur & F_SEAL_SEAL != 0 { return Err(EPERM); }
        match s.compare_exchange(cur, cur | add, core::sync::atomic::Ordering::AcqRel, core::sync::atomic::Ordering::Acquire) {
            Ok(_) => return Ok(()),
            Err(c) => cur = c,
        }
    }
}

/// memfd_create(2): a regular tmpfs file in no directory, on a kernel-internal tmpfs
/// (Linux's shm_mnt). Its dentry is named "memfd:<name>" (readlink /proc/self/fd/N
/// shows "/memfd:<name> (deleted)" on Linux; here "/memfd:<name>"). Seals
/// (F_ADD_SEALS) need MFD_ALLOW_SEALING; without it the file starts with F_SEAL_SEAL.
pub fn new_memfd(name: &str, allow_sealing: bool) -> super::FileRef {
    static MNT: spin::Once<Arc<super::mount::Mount>> = spin::Once::new();
    let m = MNT.call_once(|| {
        let (sb, root) = new_instance("memfd", 0, 0o1777);
        super::mount::kern_mount(sb, root)
    });
    let root = m.root.inode().expect("memfd root");
    let inode = new_inode(&m.sb, &ops_of(&root).fs, S_IFREG | 0o777, 0, Node::File(Arc::new(SpinLockNoIrq::new(None))), root.ino);
    inode.meta.lock().nlink = 0;
    let seals: Arc<dyn core::any::Any + Send + Sync> = Arc::new(Seals(core::sync::atomic::AtomicU32::new(if allow_sealing { 0 } else { F_SEAL_SEAL })));
    *inode.private.lock() = Some(seals);
    let mut dname = String::from("memfd:");
    dname.push_str(name);
    let d = super::dentry::Dentry::new_anon(&m.sb, Some(m.root.clone()), &dname, inode);
    let path = super::mount::Path { mnt: m.clone(), dentry: d };
    File::new(path, super::O_RDWR, Arc::new(TmpFile))
}

/// Is `i` a tmpfs inode?
pub fn is_tmpfs(i: &Inode) -> bool { i.ops.as_any().is::<TmpOps>() }
