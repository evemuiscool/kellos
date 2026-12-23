//! Pipes and FIFOs.
//!
//! An anonymous pipe (pipe2) is a pair of files on an inode of the internal "pipefs"
//! mount (fstat shows a FIFO; /proc/<pid>/fd shows "pipe:[ino]"). A named FIFO
//! (mknod/mkfifo, on any filesystem) gets its pipe when first opened, kept in the
//! inode's `private` while the inode lives. Opening follows Linux:
//! - O_RDONLY waits for a writer (not with O_NONBLOCK),
//! - O_WRONLY waits for a reader (with O_NONBLOCK and no reader: ENXIO),
//! - O_RDWR never waits.
use super::file::{File, FileOps, PollState, PollWait};
use super::inode::{InodeMeta, InodeOps};
use super::mount::{self, Mount, Path};
use super::{Dentry, FileRef, Inode, InodeRef, Result, StatFs, SuperBlock};
use super::{O_ACCMODE, O_NONBLOCK, O_RDONLY, O_RDWR, O_WRONLY, S_IFDIR, S_IFIFO};
use crate::pipe::{self, PipeRef};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const PIPEFS_MAGIC: u64 = 0x5049_5045;

/// One end of a pipe: the pipe and whether this is the write end (an O_RDWR FIFO open
/// is both).
struct PipeEnd { pipe: PipeRef, read: bool, write: bool }

struct PipeFile;

fn end(f: &File) -> Result<(PipeRef, bool, bool)> {
    let p = f.private.lock();
    let e = p.as_ref().and_then(|b| b.downcast_ref::<PipeEnd>()).ok_or(EBADF)?;
    Ok((e.pipe.clone(), e.read, e.write))
}

impl FileOps for PipeFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        let (p, r, _) = end(f)?;
        if !r { return Err(EBADF); }
        pipe::read(&p, buf, f.nonblock())
    }
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let (p, _, w) = end(f)?;
        if !w { return Err(EBADF); }
        pipe::write_mode(&p, buf, f.nonblock(), f.flags() & super::O_DIRECT != 0)
    }
    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> {
        const FIONREAD: u64 = 0x541B;
        if cmd != FIONREAD { return Err(ENOTTY); }
        let (p, _, _) = end(f)?;
        crate::syscall::write_user(arg, pipe::queued(&p) as u32)?;
        Ok(0)
    }
    fn poll(&self, f: &File) -> PollState {
        let Ok((p, r, w)) = end(f) else { return (false, false, true) };
        let (rr, _, rh) = if r { pipe::poll_state(&p, false) } else { (false, false, false) };
        let (_, ww, wh) = if w { pipe::poll_state(&p, true) } else { (false, false, false) };
        // An O_RDWR FIFO end is never hung up (it is its own other end).
        (rr, ww, (rh || wh) && !(r && w))
    }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> {
        match end(f) {
            Ok((p, _, _)) => alloc::vec![PollWait::Shared(p.readq.clone()), PollWait::Shared(p.writeq.clone())],
            Err(_) => Vec::new(),
        }
    }
    fn release(&self, f: &File) {
        if let Ok((p, r, w)) = end(f) {
            if r { pipe::close_end(&p, false); }
            if w { pipe::close_end(&p, true); }
        }
    }
    fn seekable(&self) -> bool { false }
}

// ---------------- anonymous pipes ----------------

struct PipeInodeOps;
impl InodeOps for PipeInodeOps {
    /// Re-opening a pipe (/proc/self/fd/N) opens it like a FIFO (see `FifoFile::open`
    /// for the difference).
    fn file_ops(&self, _inode: &InodeRef) -> Arc<dyn FileOps> { Arc::new(FifoFile) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

struct PipeFs;
impl super::FileSystem for PipeFs {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> { Ok(StatFs { fs_type: PIPEFS_MAGIC, bsize: 4096, namelen: 255, ..Default::default() }) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

static MNT: spin::Once<Arc<Mount>> = spin::Once::new();
static NEXT_INO: AtomicU64 = AtomicU64::new(2);

fn mnt() -> &'static Arc<Mount> {
    MNT.call_once(|| {
        let sb = SuperBlock::new(mount::anon_dev(), "pipefs", PIPEFS_MAGIC, 4096, 0, "pipefs", Box::new(PipeFs));
        let meta = InodeMeta { mode: S_IFDIR | 0o755, nlink: 2, ..Default::default() };
        let root = Inode::new(&sb, 1, meta, Box::new(PipeInodeOps), None);
        mount::kern_mount(sb, root)
    })
}

/// A new anonymous pipe: (read end, write end). `flags`: O_NONBLOCK, O_DIRECT.
pub fn new_pipe(flags: u32) -> (FileRef, FileRef) {
    let m = mnt();
    let now = super::Timespec::now();
    // Its maker's, who may open it again through /proc/self/fd (a shell's `<(...)`).
    let (uid, gid) = crate::cred::with_current_cred(|c, _| (c.fsuid, c.fsgid));
    let meta = InodeMeta { mode: S_IFIFO | 0o600, uid, gid, nlink: 1, atime: now, mtime: now, ctime: now, ..Default::default() };
    let inode = Inode::new(&m.sb, NEXT_INO.fetch_add(1, Ordering::Relaxed), meta, Box::new(PipeInodeOps), None);
    let d = Dentry::new_anon(&m.sb, Some(m.root.clone()), "pipe", inode);
    let path = Path { mnt: m.clone(), dentry: d };
    let p = pipe::new();
    *path.inode().private.lock() = Some(p.clone());
    let packets = flags & super::O_DIRECT;
    let flags = flags & O_NONBLOCK;
    let r = File::new(path.clone(), flags | O_RDONLY, Arc::new(PipeFile));
    *r.private.lock() = Some(Box::new(PipeEnd { pipe: p.clone(), read: true, write: false }));
    let w = File::new(path, flags | packets | O_WRONLY, Arc::new(PipeFile));
    *w.private.lock() = Some(Box::new(PipeEnd { pipe: p, read: false, write: true }));
    (r, w)
}

// ---------------- named FIFOs ----------------

/// The pipe of a FIFO inode (made on first open).
fn fifo_pipe(inode: &Inode) -> PipeRef {
    let mut p = inode.private.lock();
    if let Some(x) = p.as_ref().and_then(|a| a.clone().downcast::<pipe::Pipe>().ok()) { return x; }
    let new = pipe::new_unopened();
    *p = Some(new.clone());
    new
}

struct FifoFile;

impl FileOps for FifoFile {
    fn open(&self, f: &File) -> Result<()> {
        let p = fifo_pipe(&f.inode);
        let acc = f.flags() & O_ACCMODE;
        let (read, write) = (acc == O_RDONLY || acc == O_RDWR, acc == O_WRONLY || acc == O_RDWR);
        let nonblock = f.nonblock();
        // Re-opening an anonymous pipe never waits for (or requires) the other end
        // (Linux: `is_pipe` in `fifo_open`): bash's `<(...)` opens /dev/fd/63 when the
        // writer may already have finished and closed it.
        let anon = f.inode.ops.as_any().is::<PipeInodeOps>();
        if acc == O_WRONLY && nonblock && !anon && pipe::counts(&p).0 == 0 { return Err(ENXIO); }
        if read { pipe::open_end(&p, false); }
        if write { pipe::open_end(&p, true); }
        *f.private.lock() = Some(Box::new(PipeEnd { pipe: p.clone(), read, write }));
        if acc == O_RDWR || nonblock || anon { return Ok(()); }
        // Wait for the other end (an open of it since we started counts, even if it
        // has been closed again).
        let (_, _, r0, w0) = pipe::counts(&p);
        let (q, other) = if read { (p.readq.clone(), true) } else { (p.writeq.clone(), false) };
        let r = q.wait_event_interruptible(|| {
            let (rs, ws, ro, wo) = pipe::counts(&p);
            if other { ws > 0 || wo > w0 } else { rs > 0 || ro > r0 }
        });
        // Interrupted: File::drop (release) closes our end.
        r.map_err(|_| ERESTARTSYS)
    }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { PipeFile.read(f, buf, pos) }
    fn write(&self, f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> { PipeFile.write(f, buf, pos) }
    fn ioctl(&self, f: &File, cmd: u64, arg: u64) -> Result<u64> { PipeFile.ioctl(f, cmd, arg) }
    fn poll(&self, f: &File) -> PollState { PipeFile.poll(f) }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> { PipeFile.poll_queues(f) }
    fn release(&self, f: &File) { PipeFile.release(f) }
    fn seekable(&self) -> bool { false }
}

/// File operations of a named FIFO.
pub fn fifo_fops() -> Arc<dyn FileOps> { Arc::new(FifoFile) }
