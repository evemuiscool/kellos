//! Open file descriptions (`File`) and their operations (`FileOps`).
//!
//! A `File` is what open() creates and what fds point to: dup(), dup2(), fork() and
//! SCM-less fd passing all share one `File`, so they share its offset and status flags
//! (O_APPEND, O_NONBLOCK). close-on-exec is a property of the fd slot, not of the file.
//!
//! The offset lives behind a sleeping lock (`pos`) held across the whole read or write
//! of a seekable file, so two threads of the same open file see sequential offsets
//! (Linux's f_pos_lock). Regular-file writes also hold the inode lock across the copy,
//! which makes O_APPEND atomic: finding the end and writing there is one step.
use super::pagecache::{self, PAGE};
use super::{InodeRef, Path, Result, Stat};
use crate::page;
use crate::sync::{Mutex, SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::sync::atomic::{AtomicU32, Ordering};

pub type FileRef = Arc<File>;

pub struct File {
    pub path: Path,
    pub inode: InodeRef,
    flags: AtomicU32,
    pub pos: Mutex<u64>,
    pub fops: Arc<dyn FileOps>,
    /// Per-open state of the file type (a /proc snapshot, the end of a pipe).
    pub private: SpinLockNoIrq<Option<Box<dyn Any + Send>>>,
}

/// A wait queue poll()/select() sleep on.
pub enum PollWait { Static(&'static WaitQueue), Shared(Arc<WaitQueue>) }

/// Readiness for poll(): (readable, writable, hung up).
pub type PollState = (bool, bool, bool);

/// Per-file-type operations. `pos` is the file offset (a scratch copy for files that
/// aren't seekable); implementations advance it.
#[allow(unused_variables)]
pub trait FileOps: Send + Sync + 'static {
    /// The file was just opened (FIFOs wait for their other end here).
    fn open(&self, f: &File) -> Result<()> { Ok(()) }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { Err(EINVAL) }
    fn write(&self, f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> { Err(EINVAL) }
    /// SEEK_SET/CUR/END (and SEEK_DATA/HOLE). The default uses the inode's size.
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> { generic_llseek(f, pos, off, whence) }
    /// Directory entries from `*pos`; `emit(name, ino, d_type, next_pos)` returns false
    /// when the caller's buffer is full. `*pos` ends at the next entry to return.
    fn readdir(&self, f: &File, pos: &mut u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> { Err(ENOTDIR) }
    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> { Err(ENOTTY) }
    fn poll(&self, f: &File) -> PollState { (true, true, false) }
    /// Where to sleep until `poll` may change.
    fn poll_queues(&self, f: &File) -> Vec<PollWait> { Vec::new() }
    /// mmap(): set up `vma` (already holding the file, its flags and `pgoff`; not yet in
    /// the address space). Page-cache files point it at their pages
    /// (`generic_file_mmap`); drivers call `mm::remap_pfn_range` or install `VmOps`.
    fn mmap(&self, f: &File, vma: &mut crate::mm::Vma) -> Result<()> { Err(ENODEV) }
    /// Call `mmap` only once the mapping's address is chosen, with the address space's
    /// VMA lock held (Linux's order; C drivers need it). Such an mmap must not take
    /// locks that come before `Mm::vm` (an inode's).
    fn mmap_late(&self) -> bool { false }
    fn fsync(&self, f: &File, datasync: bool) -> Result<()> { Ok(()) }
    /// The last reference to the open file is gone.
    fn release(&self, f: &File) {}
    /// Has an offset (lseek works, reads and writes move it).
    fn seekable(&self) -> bool { true }
    /// A socket: its id in the network stack.
    fn socket(&self) -> Option<&crate::net::SockRef> { None }
    fn is_tty(&self) -> bool { false }
    /// For callers that need the concrete type behind a `File` (the C driver API's
    /// fget() finds the C file of a character device this way).
    fn as_any(&self) -> Option<&dyn Any> { None }
}

impl File {
    pub fn new(path: Path, flags: u32, fops: Arc<dyn FileOps>) -> FileRef {
        let inode = path.inode();
        Arc::new(File { path, inode, flags: AtomicU32::new(flags), pos: Mutex::new(0), fops, private: SpinLockNoIrq::new(None) })
    }

    pub fn flags(&self) -> u32 { self.flags.load(Ordering::Relaxed) }
    /// F_SETFL: only O_APPEND and O_NONBLOCK change (and O_DIRECT on a pipe).
    pub fn set_status_flags(&self, flags: u32) {
        let mut keep = super::O_APPEND | super::O_NONBLOCK;
        if self.inode.mode() & super::S_IFMT == super::S_IFIFO { keep |= super::O_DIRECT; }
        let _ = self.flags.try_update(Ordering::Relaxed, Ordering::Relaxed, |f| Some((f & !keep) | (flags & keep)));
    }
    pub fn readable(&self) -> bool { self.flags() & super::O_ACCMODE != super::O_WRONLY && self.flags() & super::O_PATH == 0 }
    pub fn writable(&self) -> bool { self.flags() & super::O_ACCMODE != super::O_RDONLY && self.flags() & super::O_PATH == 0 }
    pub fn nonblock(&self) -> bool { self.flags() & super::O_NONBLOCK != 0 }

    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        if !self.readable() { return Err(EBADF); }
        if !self.fops.seekable() { let mut p = 0; return self.fops.read(self, buf, &mut p); }
        let mut pos = self.pos.lock();
        self.fops.read(self, buf, &mut pos)
    }

    pub fn write(&self, buf: &[u8]) -> Result<usize> {
        if !self.writable() { return Err(EBADF); }
        if !self.fops.seekable() { let mut p = 0; return self.fops.write(self, buf, &mut p); }
        let mut pos = self.pos.lock();
        self.fops.write(self, buf, &mut pos)
    }

    /// pread: at `off`, the file offset unchanged.
    pub fn pread(&self, buf: &mut [u8], off: u64) -> Result<usize> {
        if !self.readable() { return Err(EBADF); }
        if !self.fops.seekable() { return Err(ESPIPE); }
        let mut p = off;
        self.fops.read(self, buf, &mut p)
    }

    pub fn pwrite(&self, buf: &[u8], off: u64) -> Result<usize> {
        if !self.writable() { return Err(EBADF); }
        if !self.fops.seekable() { return Err(ESPIPE); }
        let mut p = off;
        self.fops.write(self, buf, &mut p)
    }

    pub fn lseek(&self, off: i64, whence: u32) -> Result<u64> {
        if !self.fops.seekable() { return Err(ESPIPE); }
        let mut pos = self.pos.lock();
        self.fops.llseek(self, &mut pos, off, whence)
    }

    pub fn stat(&self) -> Result<Stat> { self.inode.ops.getattr(&self.inode) }

    pub fn fsync(&self, datasync: bool) -> Result<()> { self.fops.fsync(self, datasync) }
}

impl Drop for File {
    fn drop(&mut self) { self.fops.release(self); }
}

pub const SEEK_SET: u32 = 0;
pub const SEEK_CUR: u32 = 1;
pub const SEEK_END: u32 = 2;
pub const SEEK_DATA: u32 = 3;
pub const SEEK_HOLE: u32 = 4;

pub fn generic_llseek(f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
    let size = f.inode.size() as i64;
    let new = match whence {
        SEEK_SET => off,
        SEEK_CUR => (*pos as i64).checked_add(off).ok_or(EINVAL)?,
        SEEK_END => size.checked_add(off).ok_or(EINVAL)?,
        // No hole tracking: all data, one hole at the end.
        SEEK_DATA => { if off >= size { return Err(ENXIO); } off }
        SEEK_HOLE => { if off >= size { return Err(ENXIO); } size }
        _ => return Err(EINVAL),
    };
    if new < 0 { return Err(EINVAL); }
    *pos = new as u64;
    Ok(*pos)
}

// ---------------- regular files on the page cache ----------------

/// Read from a regular file through its page cache.
pub fn generic_file_read(f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
    let m = f.inode.mapping.as_ref().ok_or(EINVAL)?;
    let n = m.read(f.inode.size(), *pos, buf)?;
    *pos += n as u64;
    Ok(n)
}

/// Write to a regular file through its page cache. Holds the inode lock across the
/// whole write (O_APPEND atomicity, size updates). Short only on ENOSPC/EFBIG after
/// some bytes went in.
pub fn generic_file_write(f: &File, data: &[u8], pos: &mut u64) -> Result<usize> {
    let inode = &f.inode;
    let m = inode.mapping.as_ref().ok_or(EINVAL)?;
    inode.sb.check_writable()?;
    if inode.swapfile.load(core::sync::atomic::Ordering::Acquire) { return Err(ETXTBSY); }
    let _g = inode.lock.lock();
    super::kill_suid(inode)?;
    if f.flags() & super::O_APPEND != 0 { *pos = inode.size(); }
    let n = write_locked(inode, m, *pos, data)?;
    *pos += n as u64;
    drop(_g);
    pagecache::balance_dirty(m);
    Ok(n)
}

/// The body of a write with the inode lock held: allocate storage, copy into pages,
/// mark them dirty, grow the size.
pub fn write_locked(inode: &InodeRef, m: &pagecache::AddressSpace, start: u64, data: &[u8]) -> Result<usize> {
    if data.is_empty() { return Ok(0); }
    start.checked_add(data.len() as u64).filter(|&e| e <= MAX_FILE_SIZE).ok_or(EFBIG)?;
    let mut done = 0usize;
    let mut err = None;
    while done < data.len() {
        let p = start + done as u64;
        let (idx, off) = (p / PAGE as u64, (p % PAGE as u64) as usize);
        let len = (PAGE - off).min(data.len() - done);
        let size = inode.size();
        let beyond = idx * PAGE as u64 >= size;
        let pg = match m.grab_for_write(idx, off, off + len, beyond) {
            Ok(pg) => pg,
            Err(e) => { err = Some(e); break; }
        };
        let fresh = match m.ops.prepare_write(p, len as u64) {
            Ok(mask) => mask,
            Err(e) => { pg.page().unlock(); err = Some(e); break; }
        };
        if fresh != 0 && !pg.page().test(crate::page::PG_UPTODATE) {
            // Only part of the page was going to be written: the rest of a new block
            // must be zeros, not whatever the frame held.
            pg.bytes().fill(0);
        }
        pg.bytes()[off..off + len].copy_from_slice(&data[done..done + len]);
        m.set_dirty(&pg, page::sectors_for(off, off + len) | fresh);
        m.ops.write_end(p, len as u64);
        pg.page().unlock();
        done += len;
        let end = start + done as u64;
        let mut meta = inode.meta.lock();
        if end > meta.size { meta.size = end; }
    }
    if done > 0 {
        inode.touch_mc();
        inode.write_back()?;
    }
    match err {
        Some(e) if done == 0 => Err(e),
        _ => Ok(done),
    }
}

/// Largest file we allow (ext2's triple-indirect limit at 1 KiB blocks is ~16 GiB).
pub const MAX_FILE_SIZE: u64 = 1 << 40;

/// fsync for page-cache files: data, then the inode, then the filesystem's metadata.
pub fn generic_fsync(f: &File) -> Result<()> {
    if let Some(m) = &f.inode.mapping { m.writeback()?; }
    f.inode.write_back()?;
    f.inode.sb.fs.sync(&f.inode.sb, true)
}

/// mmap of a file in the page cache: its pages are the mapping's.
pub fn generic_file_mmap(f: &File, vma: &mut crate::mm::Vma) -> Result<()> {
    let m = f.inode.mapping.as_ref().ok_or(ENODEV)?;
    if vma.is_shared() && vma.flags & crate::mm::VM_WRITE != 0 { f.inode.sb.check_writable()?; }
    vma.mapping = Some(m.clone());
    Ok(())
}

/// FileOps of regular files whose data is in the page cache.
pub struct RegularFile;

impl FileOps for RegularFile {
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { generic_file_read(f, buf, pos) }
    fn write(&self, f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> { generic_file_write(f, buf, pos) }
    fn mmap(&self, f: &File, vma: &mut crate::mm::Vma) -> Result<()> { generic_file_mmap(f, vma) }
    fn fsync(&self, f: &File, _datasync: bool) -> Result<()> { generic_fsync(f) }
}

/// FileOps of directories: listing through `InodeOps::readdir`.
pub struct DirFile;

impl FileOps for DirFile {
    fn read(&self, _f: &File, _buf: &mut [u8], _pos: &mut u64) -> Result<usize> { Err(EISDIR) }
    fn write(&self, _f: &File, _buf: &[u8], _pos: &mut u64) -> Result<usize> { Err(EISDIR) }
    fn readdir(&self, f: &File, pos: &mut u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        let mut next = *pos;
        let r = f.inode.ops.readdir(&f.inode, *pos, &mut |name, ino, t, np| {
            if !emit(name, ino, t, np) { return false; }
            next = np;
            true
        });
        *pos = next;
        r
    }
    fn llseek(&self, _f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        // Directory offsets are cookies: only absolute positions (and "where am I").
        match whence {
            SEEK_SET if off >= 0 => { *pos = off as u64; Ok(*pos) }
            SEEK_CUR if off == 0 => Ok(*pos),
            _ => Err(EINVAL),
        }
    }
    fn fsync(&self, f: &File, _datasync: bool) -> Result<()> { f.inode.sb.fs.sync(&f.inode.sb, true) }
}

/// A file whose contents are generated when it is opened (/proc, /dev/kmsg): the
/// snapshot is kept in `File::private`.
pub struct SnapshotFile(pub fn() -> Vec<u8>);

impl FileOps for SnapshotFile {
    fn open(&self, f: &File) -> Result<()> {
        *f.private.lock() = Some(Box::new((self.0)()));
        Ok(())
    }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> {
        let p = f.private.lock();
        let data = p.as_ref().and_then(|b| b.downcast_ref::<Vec<u8>>()).ok_or(EINVAL)?;
        let start = (*pos as usize).min(data.len());
        let n = buf.len().min(data.len() - start);
        buf[..n].copy_from_slice(&data[start..start + n]);
        *pos += n as u64;
        Ok(n)
    }
    fn write(&self, _f: &File, _buf: &[u8], _pos: &mut u64) -> Result<usize> { Err(EACCES) }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        let len = f.private.lock().as_ref().and_then(|b| b.downcast_ref::<Vec<u8>>()).map(|v| v.len()).unwrap_or(0) as i64;
        let new = match whence {
            SEEK_SET => off,
            SEEK_CUR => (*pos as i64).checked_add(off).ok_or(EINVAL)?,
            SEEK_END => len.checked_add(off).ok_or(EINVAL)?,
            _ => return Err(EINVAL),
        };
        if new < 0 { return Err(EINVAL); }
        *pos = new as u64;
        Ok(*pos)
    }
}
