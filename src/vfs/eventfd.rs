//! eventfd: a 64-bit counter behind a file descriptor (Linux's fs/eventfd.c).
//!
//! write(8 bytes) adds to the counter (sleeping while it would pass 2^64 - 2); read(8
//! bytes) returns the counter and zeroes it, or with EFD_SEMAPHORE returns 1 and takes
//! one off; it sleeps while the counter is 0. poll: readable while the counter is
//! non-zero, writable while 1 more fits. NVIDIA's libcuda makes one at cuInit.
//!
//! These files (and epoll's) live on an internal "anon_inodefs" mount, as on Linux (/proc/<pid>/fd
//! shows "anon_inode:[eventfd]").
use super::file::{File, FileOps, PollState, PollWait};
use super::inode::{InodeMeta, InodeOps};
use super::mount::{self, Mount, Path};
use super::{Dentry, FileRef, Inode, InodeRef, Result, StatFs, SuperBlock};
use super::{O_NONBLOCK, O_RDWR, S_IFDIR};
use crate::sync::{SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;

pub const EFD_SEMAPHORE: u32 = 1;
const MAX: u64 = u64::MAX - 1;

struct EventFd {
    count: SpinLockNoIrq<u64>,
    semaphore: bool,
    /// Readers wait here for a non-zero count; writers wait for room. Every change
    /// wakes both (as Linux's single wait queue does).
    wq: Arc<WaitQueue>,
}

struct EventFdFile;

fn efd(f: &File) -> Result<Arc<EventFd>> {
    let p = f.private.lock();
    p.as_ref().and_then(|b| b.downcast_ref::<Arc<EventFd>>()).cloned().ok_or(EBADF)
}

impl EventFd {
    /// Take from the counter if non-zero: what read returns.
    fn try_take(&self) -> Option<u64> {
        let mut c = self.count.lock();
        if *c == 0 { return None; }
        let v = if self.semaphore { 1 } else { *c };
        *c -= v;
        Some(v)
    }
    /// Add `v` if the counter stays at most MAX.
    fn try_add(&self, v: u64) -> bool {
        let mut c = self.count.lock();
        if MAX - *c < v { return false; }
        *c += v;
        true
    }
}

impl FileOps for EventFdFile {
    fn read(&self, f: &File, buf: &mut [u8], _pos: &mut u64) -> Result<usize> {
        if buf.len() < 8 { return Err(EINVAL); }
        let e = efd(f)?;
        let mut got = e.try_take();
        if got.is_none() {
            if f.nonblock() { return Err(EAGAIN); }
            e.wq.wait_event_interruptible(|| { got = e.try_take(); got.is_some() }).map_err(|_| ERESTARTSYS)?;
        }
        buf[..8].copy_from_slice(&got.unwrap().to_ne_bytes());
        e.wq.wake_all();
        Ok(8)
    }
    fn write(&self, f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        if buf.len() < 8 { return Err(EINVAL); }
        let v = u64::from_ne_bytes(buf[..8].try_into().unwrap());
        if v == u64::MAX { return Err(EINVAL); }
        let e = efd(f)?;
        if !e.try_add(v) {
            if f.nonblock() { return Err(EAGAIN); }
            e.wq.wait_event_interruptible(|| e.try_add(v)).map_err(|_| ERESTARTSYS)?;
        }
        if v != 0 { e.wq.wake_all(); }
        Ok(8)
    }
    fn poll(&self, f: &File) -> PollState {
        let Ok(e) = efd(f) else { return (false, false, true) };
        let c = *e.count.lock();
        (c > 0, c < MAX, false)
    }
    fn poll_queues(&self, f: &File) -> Vec<PollWait> {
        match efd(f) {
            Ok(e) => alloc::vec![PollWait::Shared(e.wq.clone())],
            Err(_) => Vec::new(),
        }
    }
    fn seekable(&self) -> bool { false }
}

struct NoReopen;
impl FileOps for NoReopen {
    fn open(&self, _f: &File) -> Result<()> { Err(ENXIO) }
}

struct AnonInodeOps;
impl InodeOps for AnonInodeOps {
    /// Re-opening an eventfd by path (/proc/self/fd/N) is not supported.
    fn file_ops(&self, _inode: &InodeRef) -> Arc<dyn FileOps> { Arc::new(NoReopen) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

struct AnonFs;
impl super::FileSystem for AnonFs {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> { Ok(StatFs { fs_type: ANON_INODE_FS_MAGIC, bsize: 4096, namelen: 255, ..Default::default() }) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

static MNT: spin::Once<Arc<Mount>> = spin::Once::new();
static NEXT_INO: AtomicU64 = AtomicU64::new(2);

fn mnt() -> &'static Arc<Mount> {
    MNT.call_once(|| {
        let sb = SuperBlock::new(mount::anon_dev(), "anon_inodefs", ANON_INODE_FS_MAGIC, 4096, 0, "anon_inodefs", Box::new(AnonFs));
        let meta = InodeMeta { mode: S_IFDIR | 0o755, nlink: 2, ..Default::default() };
        let root = Inode::new(&sb, 1, meta, Box::new(AnonInodeOps), None);
        mount::kern_mount(sb, root)
    })
}

/// A file on the anon_inodefs mount: `name` is what /proc/<pid>/fd shows after
/// "anon_inode:" (e.g. "[eventfd]"); `private` goes in `File::private`.
pub fn new_anon_file(name: &str, flags: u32, fops: Arc<dyn FileOps>, private: Box<dyn core::any::Any + Send>) -> FileRef {
    let m = mnt();
    let now = super::Timespec::now();
    let meta = InodeMeta { mode: 0o600, nlink: 1, atime: now, mtime: now, ctime: now, ..Default::default() };
    let inode: InodeRef = Inode::new(&m.sb, NEXT_INO.fetch_add(1, Ordering::Relaxed), meta, Box::new(AnonInodeOps), None);
    let d = Dentry::new_anon(&m.sb, Some(m.root.clone()), name, inode);
    let path = Path { mnt: m.clone(), dentry: d };
    let f = File::new(path, flags, fops);
    *f.private.lock() = Some(private);
    f
}

/// A new eventfd starting at `initval`. `flags`: O_NONBLOCK, EFD_SEMAPHORE.
pub fn new_eventfd(initval: u32, flags: u32) -> FileRef {
    let e = Arc::new(EventFd { count: SpinLockNoIrq::new(initval as u64), semaphore: flags & EFD_SEMAPHORE != 0, wq: WaitQueue::new_arc() });
    new_anon_file("[eventfd]", (flags & O_NONBLOCK) | O_RDWR, Arc::new(EventFdFile), Box::new(e))
}
