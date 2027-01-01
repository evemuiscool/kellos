//! The "9p" filesystem: a directory of the host's, shared through virtio-9p
//! (drivers/virtio/p9.rs). `mount -t 9p TAG /mnt`, TAG being the host's mount tag.
//! Protocol: 9P2000.L (Linux's Documentation/filesystems/9p, diod's protocol.md).
//!
//! The host's programs change the files too, so little is kept:
//! - Names are asked for again at every use (`InodeOps::revalidate`), and attributes at
//!   every stat.
//! - read() and write() go straight to the host. Only mappings (and running programs) use
//!   the page cache, which is emptied when the host's size or mtime is no longer what it
//!   was. Pages changed through a shared mapping are written back before this kernel
//!   reads the file, at msync/fsync, and when it is closed.
//!
//! A fid is the host's handle on a file. Each inode has one for its path, and while the
//! file is open here one or two opened ones, which keep working after an unlink.
//!
//! The host decides what its server may do; ownership may not be changeable there, in
//! which case new files belong to whoever runs it. No extended attributes or locks on the
//! host's side (flock and fcntl locks hold among programs here).
use crate::drivers::virtio::p9::{self, Channel};
use crate::sync::{Mutex, SpinLockNoIrq};
use crate::syscall::errno::*;
use crate::vfs::file::{generic_file_mmap, generic_llseek, DirFile, File, FileOps, SEEK_END};
use crate::vfs::inode::{Inode, InodeMeta, InodeOps, InodeRef, SetAttr};
use crate::vfs::mount::{self, FileSystem, FileSystemType, SuperBlock, MS_RDONLY};
use crate::vfs::pagecache::{self, AddressSpace, AddressSpaceOps, PAGE};
use crate::vfs::{self, Result, Stat, StatFs, Timespec, S_IFMT};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

const V9FS_MAGIC: u64 = 0x0102_1997;

const TSTATFS: u8 = 8;
const TLOPEN: u8 = 12;
const TLCREATE: u8 = 14;
const TSYMLINK: u8 = 16;
const TMKNOD: u8 = 18;
const TREADLINK: u8 = 22;
const TGETATTR: u8 = 24;
const TSETATTR: u8 = 26;
const TREADDIR: u8 = 40;
const TFSYNC: u8 = 50;
const TLINK: u8 = 70;
const TMKDIR: u8 = 72;
const TRENAMEAT: u8 = 74;
const TUNLINKAT: u8 = 76;
const TATTACH: u8 = 104;
const TWALK: u8 = 110;
const TREAD: u8 = 116;
const TWRITE: u8 = 118;
const TCLUNK: u8 = 120;

const NOFID: u32 = u32::MAX;
const AT_REMOVEDIR: u32 = 0x200;
/// Tgetattr: everything stat() shows.
const GETATTR_BASIC: u64 = 0x7FF;

// ---------------- messages ----------------

/// A message body being put together.
struct Msg(Vec<u8>);

impl Msg {
    fn new() -> Msg { Msg(Vec::with_capacity(64)) }
    fn u16(mut self, v: u16) -> Msg { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn u32(mut self, v: u32) -> Msg { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn u64(mut self, v: u64) -> Msg { self.0.extend_from_slice(&v.to_le_bytes()); self }
    fn str(self, s: &str) -> Msg { let mut m = self.u16(s.len() as u16); m.0.extend_from_slice(s.as_bytes()); m }
}

/// A reply being taken apart. Reading past its end gives EIO.
struct Reply<'a>(&'a [u8]);

impl<'a> Reply<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.0.len() { return Err(EIO); }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8> { Ok(self.bytes(1)?[0]) }
    fn u16(&mut self) -> Result<u16> { Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap())) }
    fn u32(&mut self) -> Result<u32> { Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap())) }
    fn u64(&mut self) -> Result<u64> { Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap())) }
    fn time(&mut self) -> Result<Timespec> {
        let (sec, nsec) = (self.u64()? as i64, self.u64()?);
        Ok(Timespec { sec, nsec: nsec.min(999_999_999) as u32 })
    }
    /// qid: type, version, path (the inode number).
    fn qid(&mut self) -> Result<u64> { self.bytes(5)?; self.u64() }
}

/// A fid, given back to the host when dropped.
struct Fid { ch: Arc<Channel>, n: u32 }

impl Drop for Fid {
    fn drop(&mut self) {
        let (ch, n) = (self.ch.clone(), self.n);
        mount::run_or_defer(Box::new(move || { let _ = ch.rpc(TCLUNK, &[&n.to_le_bytes()]); }));
    }
}

/// What Tgetattr says.
struct Attr { ino: u64, meta: InodeMeta }

impl Fid {
    fn rpc(&self, ty: u8, m: Msg) -> Result<Vec<u8>> { self.ch.rpc(ty, &[&m.0]) }

    /// A new fid for `name` in this directory, or with None for the same file.
    fn walk(&self, name: Option<&str>) -> Result<Fid> {
        let n = self.ch.new_fid();
        let m = Msg::new().u32(self.n).u32(n).u16(name.is_some() as u16);
        let r = self.rpc(TWALK, match name { Some(s) => m.str(s), None => m })?;
        // Fewer names than asked for: the new fid wasn't made.
        if Reply(&r).u16()? != name.is_some() as u16 { return Err(ENOENT); }
        Ok(Fid { ch: self.ch.clone(), n })
    }

    /// The same file, opened (`flags` as on Linux).
    fn opened(&self, flags: u32) -> Result<Fid> {
        let f = self.walk(None)?;
        f.rpc(TLOPEN, Msg::new().u32(f.n).u32(flags))?;
        Ok(f)
    }

    fn getattr(&self) -> Result<Attr> {
        let r = self.rpc(TGETATTR, Msg::new().u32(self.n).u64(GETATTR_BASIC))?;
        let mut r = Reply(&r);
        r.u64()?; // which fields are valid: all of the basic ones
        let ino = r.qid()?;
        let (mode, uid, gid, nlink) = (r.u32()?, r.u32()?, r.u32()?, r.u64()?);
        let (rdev, size, _blksize, blocks) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        let (atime, mtime, ctime) = (r.time()?, r.time()?, r.time()?);
        Ok(Attr { ino, meta: InodeMeta { mode, uid, gid, nlink: nlink as u32, size, blocks, atime, mtime, ctime, rdev } })
    }

    fn read(&self, pos: u64, n: usize) -> Result<Vec<u8>> {
        let mut r = self.rpc(TREAD, Msg::new().u32(self.n).u64(pos).u32(n.min(self.ch.io) as u32))?;
        let len = Reply(&r).u32()? as usize;
        if len > n || 4 + len > r.len() { return Err(EIO); }
        r.truncate(4 + len);
        r.drain(..4);
        Ok(r)
    }

    /// `wait`: until the channel is free, else EAGAIN.
    fn write(&self, pos: u64, data: &[u8], wait: bool) -> Result<usize> {
        let data = &data[..data.len().min(self.ch.io)];
        let m = Msg::new().u32(self.n).u64(pos).u32(data.len() as u32);
        let parts: [&[u8]; 2] = [&m.0, data];
        let r = if wait { self.ch.rpc(TWRITE, &parts) } else { self.ch.try_rpc(TWRITE, &parts) }?;
        let n = Reply(&r).u32()? as usize;
        if n == 0 || n > data.len() { return Err(EIO); }
        Ok(n)
    }
}

// ---------------- files ----------------

/// A file of the host's that is an inode here.
struct Node {
    path: SpinLockNoIrq<Arc<Fid>>,
    /// Opened fids: for reading, and for both.
    ro: Mutex<Option<Arc<Fid>>>,
    rw: Mutex<Option<Arc<Fid>>>,
    /// Open files here.
    opens: AtomicU32,
    /// Its last name was removed here: the host can't be asked about it any more.
    unlinked: AtomicBool,
    /// The host's mtime and size when the page cache was last known to be right.
    seen: SpinLockNoIrq<(Timespec, u64)>,
    /// The size, for writeback, which must not make the file longer.
    size: AtomicU64,
}

impl Node {
    fn path(&self) -> Arc<Fid> { self.path.lock().clone() }

    /// An opened fid, good for writing too if `write`.
    fn io(&self, write: bool) -> Result<Arc<Fid>> {
        if !write {
            let mut g = self.ro.lock();
            if let Some(f) = g.as_ref() { return Ok(f.clone()); }
            if let Some(f) = self.rw.lock().as_ref() { return Ok(f.clone()); }
            let f = Arc::new(self.path().opened(vfs::O_RDONLY)?);
            *g = Some(f.clone());
            return Ok(f);
        }
        let mut g = self.rw.lock();
        if let Some(f) = g.as_ref() { return Ok(f.clone()); }
        let f = Arc::new(self.path().opened(vfs::O_RDWR)?);
        *g = Some(f.clone());
        Ok(f)
    }

    /// Write dirty sectors back: `fid` opened for writing.
    fn write_dirty(&self, fid: &Fid, start: u64, bufs: &[&[u8]], masks: &[u8], wait: bool) -> Result<()> {
        let size = self.size.load(Ordering::Relaxed);
        let flush = |run: &mut (u64, Vec<u8>)| -> Result<()> {
            let (mut pos, data) = (run.0, &run.1);
            let mut data = &data[..data.len().min(size.saturating_sub(pos) as usize)];
            while !data.is_empty() {
                let n = fid.write(pos, data, wait)?;
                pos += n as u64;
                data = &data[n..];
            }
            run.1.clear();
            Ok(())
        };
        let mut run = (0u64, Vec::new());
        for (p, (buf, &mask)) in bufs.iter().zip(masks).enumerate() {
            for s in (0..8usize).filter(|s| mask & 1 << s != 0) {
                let pos = (start + p as u64) * PAGE as u64 + s as u64 * 512;
                if run.0 + run.1.len() as u64 != pos || run.1.len() + 512 > fid.ch.io { flush(&mut run)?; run.0 = pos; }
                run.1.extend_from_slice(&buf[s * 512..(s + 1) * 512]);
            }
        }
        flush(&mut run)
    }
}

/// The page cache of a regular file.
struct Pages { node: Arc<Node> }

impl AddressSpaceOps for Pages {
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()> {
        let fid = self.node.io(false)?;
        let (base, total) = (start * PAGE as u64, bufs.len() * PAGE);
        for b in bufs.iter_mut() { b.fill(0); }
        let mut done = 0;
        while done < total {
            let d = fid.read(base + done as u64, total - done)?;
            if d.is_empty() { break; }
            let mut o = 0;
            while o < d.len() {
                let (p, at) = ((done + o) / PAGE, (done + o) % PAGE);
                let n = (PAGE - at).min(d.len() - o);
                bufs[p][at..at + n].copy_from_slice(&d[o..o + n]);
                o += n;
            }
            done += d.len();
        }
        Ok(())
    }

    fn writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        let fid = self.node.io(true)?;
        self.node.write_dirty(&fid, start, bufs, masks, true)
    }

    fn try_writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> {
        // Opening takes several requests: only with the fid at hand.
        let fid = self.node.rw.try_lock().and_then(|g| g.clone()).ok_or(EAGAIN)?;
        self.node.write_dirty(&fid, start, bufs, masks, false)
    }
}

struct P9Ops { node: Arc<Node> }

fn node_of(i: &Inode) -> Result<&Arc<Node>> { Ok(&i.ops.as_any().downcast_ref::<P9Ops>().ok_or(EXDEV)?.node) }

/// Empty the page cache (and take the pages out of mappings): the file is different now.
fn forget_pages(m: &Arc<AddressSpace>, size: u64) {
    if m.nrpages() == 0 { return; }
    if m.ndirty() > 0 { let _ = m.writeback(); }
    crate::mm::unmap_mapping_range(m, 0);
    m.truncate_from(size.div_ceil(PAGE as u64));
    m.invalidate_clean();
}

/// Take over what the host says about `i`.
fn refresh(i: &InodeRef, node: &Node, a: &Attr) {
    let now = (a.meta.mtime, a.meta.size);
    let was = core::mem::replace(&mut *node.seen.lock(), now);
    node.size.store(a.meta.size, Ordering::Relaxed);
    *i.meta.lock() = a.meta.clone();
    if (was.0.sec, was.0.nsec, was.1) != (now.0.sec, now.0.nsec, now.1) {
        if let Some(m) = &i.mapping { forget_pages(m, a.meta.size); }
    }
}

/// Ask the host about `i` again.
fn update(i: &InodeRef) -> Result<()> {
    let node = node_of(i)?;
    if node.unlinked.load(Ordering::Relaxed) { return Ok(()); }
    if let Some(m) = i.mapping.as_ref().filter(|m| m.ndirty() > 0) { let _ = m.writeback(); }
    match node.path().getattr() {
        Ok(a) => { refresh(i, node, &a); Ok(()) }
        // Removed by the host: what is still open goes on.
        Err(ENOENT) if node.opens.load(Ordering::Relaxed) > 0 => Ok(()),
        Err(e) => Err(e),
    }
}

/// The inode of the file `fid` stands for.
fn inode_for(sb: &Arc<SuperBlock>, fid: Fid) -> Result<InodeRef> {
    let a = fid.getattr()?;
    let make = |fid: Fid| {
        let node = Arc::new(Node {
            path: SpinLockNoIrq::new(Arc::new(fid)), ro: Mutex::new(None), rw: Mutex::new(None), opens: AtomicU32::new(0),
            unlinked: AtomicBool::new(false), seen: SpinLockNoIrq::new((a.meta.mtime, a.meta.size)), size: AtomicU64::new(a.meta.size),
        });
        let m = vfs::is_reg(a.meta.mode).then(|| AddressSpace::new(sb, Box::new(Pages { node: node.clone() })));
        Inode::new(sb, a.ino, a.meta.clone(), Box::new(P9Ops { node }), m)
    };
    let Some(i) = sb.ifind(a.ino) else { return sb.iget(a.ino, || Ok(make(fid))) };
    let node = node_of(&i)?;
    if i.mode() & S_IFMT != a.meta.mode & S_IFMT || node.unlinked.load(Ordering::Relaxed) {
        // The host gave the number to a new file.
        let new = make(fid);
        sb.iadd(&new);
        return Ok(new);
    }
    // The name it was found by now: the old one may be gone.
    let old = core::mem::replace(&mut *node.path.lock(), Arc::new(fid));
    drop(old);
    refresh(&i, node, &a);
    Ok(i)
}

fn fsgid() -> u32 { crate::cred::with_current_cred(|c, _| c.fsgid) }

impl P9Ops {
    fn dir(&self) -> Arc<Fid> { self.node.path() }

    fn find(&self, sb: &Arc<SuperBlock>, name: &str) -> Result<Option<InodeRef>> {
        match self.dir().walk(Some(name)).and_then(|f| inode_for(sb, f)) {
            Ok(i) => Ok(Some(i)),
            Err(ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// After making `name`: its inode.
    fn made(&self, dir: &InodeRef, name: &str) -> Result<InodeRef> {
        let _ = update(dir);
        self.find(&dir.sb, name)?.ok_or(EIO)
    }
}

/// `i` lost a name.
fn lost_name(i: &InodeRef) {
    let left = { let mut m = i.meta.lock(); m.nlink = if vfs::is_dir(m.mode) { 0 } else { m.nlink.saturating_sub(1) }; m.nlink };
    if left == 0 { if let Ok(n) = node_of(i) { n.unlinked.store(true, Ordering::Relaxed); } }
}

impl InodeOps for P9Ops {
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> { self.find(&dir.sb, name) }

    fn revalidate(&self, dir: &InodeRef, name: &str, cached: Option<&InodeRef>) -> Result<bool> {
        Ok(match (self.find(&dir.sb, name)?, cached) {
            (Some(a), Some(b)) => Arc::ptr_eq(&a, b),
            (None, None) => true,
            _ => false,
        })
    }

    fn create(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let f = self.dir().walk(None)?;
        // `f` becomes the new file, opened.
        f.rpc(TLCREATE, Msg::new().u32(f.n).str(name).u32(vfs::O_RDWR | vfs::O_CREAT | vfs::O_EXCL).u32(mode & 0o7777).u32(fsgid()))?;
        let i = self.made(dir, name)?;
        *node_of(&i)?.rw.lock() = Some(Arc::new(f));
        Ok(i)
    }

    fn mkdir(&self, dir: &InodeRef, name: &str, mode: u32) -> Result<InodeRef> {
        let d = self.dir();
        d.rpc(TMKDIR, Msg::new().u32(d.n).str(name).u32(mode & 0o7777).u32(fsgid()))?;
        self.made(dir, name)
    }

    fn symlink(&self, dir: &InodeRef, name: &str, target: &str) -> Result<InodeRef> {
        let d = self.dir();
        d.rpc(TSYMLINK, Msg::new().u32(d.n).str(name).str(target).u32(fsgid()))?;
        self.made(dir, name)
    }

    fn mknod(&self, dir: &InodeRef, name: &str, mode: u32, rdev: u64) -> Result<InodeRef> {
        let d = self.dir();
        d.rpc(TMKNOD, Msg::new().u32(d.n).str(name).u32(mode).u32(vfs::major(rdev)).u32(vfs::minor(rdev)).u32(fsgid()))?;
        self.made(dir, name)
    }

    fn link(&self, dir: &InodeRef, name: &str, target: &InodeRef) -> Result<()> {
        let d = self.dir();
        d.rpc(TLINK, Msg::new().u32(d.n).u32(node_of(target)?.path().n).str(name))?;
        let _ = update(target);
        let _ = update(dir);
        Ok(())
    }

    fn unlink(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let d = self.dir();
        d.rpc(TUNLINKAT, Msg::new().u32(d.n).str(name).u32(0))?;
        lost_name(victim);
        let _ = update(dir);
        Ok(())
    }

    fn rmdir(&self, dir: &InodeRef, name: &str, victim: &InodeRef) -> Result<()> {
        let d = self.dir();
        d.rpc(TUNLINKAT, Msg::new().u32(d.n).str(name).u32(AT_REMOVEDIR))?;
        lost_name(victim);
        let _ = update(dir);
        Ok(())
    }

    fn rename(&self, odir: &InodeRef, oname: &str, ndir: &InodeRef, nname: &str, flags: u32) -> Result<()> {
        // (The VFS has seen to RENAME_NOREPLACE; the protocol has no exchange.)
        if flags & vfs::namei::RENAME_EXCHANGE != 0 { return Err(EINVAL); }
        let (o, n) = (self.dir(), node_of(ndir)?.path());
        let replaced = node_of(ndir)?.path().walk(Some(nname)).and_then(|f| inode_for(&ndir.sb, f)).ok();
        o.rpc(TRENAMEAT, Msg::new().u32(o.n).str(oname).u32(n.n).str(nname))?;
        if let Some(i) = replaced { lost_name(&i); }
        let _ = update(odir);
        let _ = update(ndir);
        Ok(())
    }

    fn readlink(&self, _inode: &InodeRef) -> Result<String> {
        let f = self.node.path();
        let r = f.rpc(TREADLINK, Msg::new().u32(f.n))?;
        let mut r = Reply(&r);
        let n = r.u16()? as usize;
        String::from_utf8(r.bytes(n)?.to_vec()).map_err(|_| EIO)
    }

    fn getattr(&self, inode: &InodeRef) -> Result<Stat> {
        update(inode)?;
        let mut s = inode.stat_from_meta();
        s.blksize = self.node.path().ch.io as u64;
        Ok(s)
    }

    fn setattr(&self, inode: &InodeRef, attr: &SetAttr) -> Result<()> {
        if attr.size.is_some() && inode.is_dir() { return Err(EISDIR); }
        if let Some(m) = inode.mapping.as_ref().filter(|m| m.ndirty() > 0) { m.writeback()?; }
        let f = self.node.path();
        let t = |t: Option<Timespec>| t.map_or((0, 0), |t| (t.sec as u64, t.nsec as u64));
        let ((asec, ansec), (msec, mnsec)) = (t(attr.atime), t(attr.mtime));
        let bit = |on: bool, b: u32| if on { b } else { 0 };
        let valid = bit(attr.mode.is_some(), 1) | bit(attr.uid.is_some(), 2) | bit(attr.gid.is_some(), 4) | bit(attr.size.is_some(), 8)
            | bit(attr.atime.is_some(), 0x10 | 0x80) | bit(attr.mtime.is_some(), 0x20 | 0x100) | 0x40;
        f.rpc(TSETATTR, Msg::new().u32(f.n).u32(valid).u32(attr.mode.unwrap_or(0) & 0o7777)
            .u32(attr.uid.unwrap_or(u32::MAX)).u32(attr.gid.unwrap_or(u32::MAX)).u64(attr.size.unwrap_or(0))
            .u64(asec).u64(ansec).u64(msec).u64(mnsec))?;
        if let Some(size) = attr.size {
            pagecache::truncate_pages(inode, size);
            inode.meta.lock().size = size;
            self.node.size.store(size, Ordering::Relaxed);
        }
        update(inode)
    }

    fn foreign_owner(&self) -> bool { true }

    fn readdir(&self, _dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        let f = self.node.path().opened(vfs::O_RDONLY | vfs::O_DIRECTORY)?;
        let mut pos = pos;
        loop {
            let r = f.rpc(TREADDIR, Msg::new().u32(f.n).u64(pos).u32(f.ch.io.min(32 * 1024) as u32))?;
            let mut r = Reply(&r);
            let n = r.u32()? as usize;
            let mut r = Reply(r.bytes(n)?);
            if r.0.is_empty() { return Ok(()); }
            // ("." and ".." are among them.)
            while !r.0.is_empty() {
                let (ino, next, ty, len) = (r.qid()?, r.u64()?, r.u8()?, r.u16()?);
                let name = r.bytes(len as usize)?;
                pos = next;
                // A name that isn't UTF-8 couldn't be looked up here.
                let Ok(name) = core::str::from_utf8(name) else { continue };
                if !emit(name, ino, ty, next) { return Ok(()); }
            }
        }
    }

    fn file_ops(&self, inode: &InodeRef) -> Arc<dyn FileOps> {
        if inode.is_dir() { Arc::new(DirFile) } else { Arc::new(P9File { opened: AtomicBool::new(false) }) }
    }

    fn as_any(&self) -> &dyn core::any::Any { self }
}

/// An open regular file.
struct P9File { opened: AtomicBool }

impl FileOps for P9File {
    fn open(&self, f: &File) -> Result<()> {
        let node = node_of(&f.inode)?;
        // Now, so that the host's refusal is open()'s, and an unlink doesn't matter later.
        node.io(f.writable())?;
        node.opens.fetch_add(1, Ordering::Relaxed);
        self.opened.store(true, Ordering::Relaxed);
        Ok(())
    }

    fn release(&self, f: &File) {
        if !self.opened.load(Ordering::Relaxed) { return; }
        let Ok(node) = node_of(&f.inode) else { return };
        if node.opens.fetch_sub(1, Ordering::Relaxed) != 1 { return; }
        let (node, m) = (node.clone(), f.inode.mapping.clone());
        mount::run_or_defer(Box::new(move || {
            if let Some(m) = m.filter(|m| m.ndirty() > 0) { let _ = m.writeback(); }
            if node.opens.load(Ordering::Relaxed) > 0 { return; }
            let fids = (node.ro.lock().take(), node.rw.lock().take());
            drop(fids);
        }));
    }

    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
        if let Some(m) = f.inode.mapping.as_ref().filter(|m| m.ndirty() > 0) { m.writeback()?; }
        let fid = node_of(&f.inode)?.io(false)?;
        let mut done = 0;
        while done < buf.len() {
            let want = (buf.len() - done).min(fid.ch.io);
            let d = match fid.read(*pos, want) {
                Ok(d) => d,
                Err(e) => return if done > 0 { Ok(done) } else { Err(e) },
            };
            // (Not straight from the channel's buffer: `buf` is the program's memory, which
            // may have to be read in, perhaps through the same channel.)
            buf[done..done + d.len()].copy_from_slice(&d);
            done += d.len();
            *pos += d.len() as u64;
            if d.len() < want { break; }
        }
        Ok(done)
    }

    fn write(&self, f: &File, data: &[u8], pos: &mut u64) -> Result<usize> {
        let i = &f.inode;
        i.sb.check_writable()?;
        if data.is_empty() { return Ok(0); }
        let _g = i.lock.lock();
        vfs::kill_suid(i)?;
        if let Some(m) = i.mapping.as_ref().filter(|m| m.ndirty() > 0) { m.writeback()?; }
        let node = node_of(i)?;
        if f.flags() & vfs::O_APPEND != 0 { update(i)?; *pos = i.size(); }
        if pos.checked_add(data.len() as u64).is_none_or(|e| e > i64::MAX as u64) { return Err(EFBIG); }
        let fid = node.io(true)?;
        let mut done = 0;
        let mut r = Ok(());
        while done < data.len() {
            // A copy first, as in `read`.
            let chunk = data[done..data.len().min(done + fid.ch.io)].to_vec();
            match fid.write(*pos, &chunk, true) {
                Ok(n) => { done += n; *pos += n as u64; }
                Err(e) => { r = Err(e); break; }
            }
        }
        if done > 0 {
            let size = { let mut m = i.meta.lock(); m.size = m.size.max(*pos); m.size };
            node.size.store(size, Ordering::Relaxed);
            i.touch_mc();
            if let Some(m) = &i.mapping { forget_pages(m, size); }
            return Ok(done);
        }
        r.map(|_| 0)
    }

    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        if whence >= SEEK_END { update(&f.inode)?; }
        generic_llseek(f, pos, off, whence)
    }

    fn mmap(&self, f: &File, vma: &mut crate::mm::Vma) -> Result<()> { generic_file_mmap(f, vma) }

    fn fsync(&self, f: &File, datasync: bool) -> Result<()> {
        if let Some(m) = &f.inode.mapping { m.writeback()?; }
        let fid = node_of(&f.inode)?.io(f.writable())?;
        fid.rpc(TFSYNC, Msg::new().u32(fid.n).u32(datasync as u32)).map(|_| ())
    }
}

// ---------------- mounting ----------------

struct P9Sb { root: Arc<Fid> }

impl FileSystem for P9Sb {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> {
        let r = self.root.rpc(TSTATFS, Msg::new().u32(self.root.n))?;
        let mut r = Reply(&r);
        let (_ty, bsize) = (r.u32()?, r.u32()?);
        let (blocks, bfree, bavail, files, ffree, _fsid) = (r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?, r.u64()?);
        Ok(StatFs { fs_type: V9FS_MAGIC, bsize: bsize as u64, blocks, bfree, bavail, files, ffree, namelen: r.u32()? as u64, flags: 0 })
    }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

struct P9Type;

impl FileSystemType for P9Type {
    fn name(&self) -> &'static str { "9p" }

    fn mount(&self, source: &str, flags: u64, data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        let (mut aname, mut uname) = ("", "root");
        for o in data.split(',').filter(|o| !o.is_empty()) {
            let (k, v) = o.split_once('=').unwrap_or((o, ""));
            match k {
                "trans" if v == "virtio" => {}
                "version" if v == "9p2000.L" => {}
                "aname" => aname = v,
                "uname" => uname = v,
                // How to cache and who accesses: as described above, whatever is asked for.
                "msize" | "cache" | "access" | "debug" | "posixacl" | "dfltuid" | "dfltgid" | "noxattr" => {}
                _ => { crate::serial_println!("[9p] unsupported mount option {}", o); return Err(EINVAL); }
            }
        }
        let ch = p9::find(source).ok_or(ENOENT)?;
        let root = Fid { n: ch.new_fid(), ch };
        root.rpc(TATTACH, Msg::new().u32(root.n).u32(NOFID).str(uname).str(aname).u32(0))?;
        let root = Arc::new(root);
        let sb = SuperBlock::new(mount::anon_dev(), "9p", V9FS_MAGIC, PAGE as u32, flags & MS_RDONLY, source, Box::new(P9Sb { root: root.clone() }));
        let i = inode_for(&sb, root.walk(None)?)?;
        if !i.is_dir() { return Err(ENOTDIR); }
        Ok((sb, i))
    }
}

static P9_TYPE: P9Type = P9Type;

pub fn register() { mount::register_fs(&P9_TYPE); }
