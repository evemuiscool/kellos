//! Sockets as files: each socket is an inode on the internal "sockfs" mount (fstat shows
//! S_IFSOCK; /proc/<pid>/fd shows "socket:[ino]"). The socket itself lives in the
//! network stack; the file has its `SockRef`, and closing the last reference closes it.
use super::file::{File, FileOps, PollState, PollWait};
use super::inode::{InodeMeta, InodeOps};
use super::mount::{self, Mount, Path};
use super::{Dentry, FileRef, Inode, InodeRef, Result, StatFs, SuperBlock};
use super::{O_NONBLOCK, O_RDWR, S_IFDIR, S_IFSOCK};
use crate::net::SockRef;
use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

pub const SOCKFS_MAGIC: u64 = 0x534F_434B;

struct SocketFile(SockRef);

impl FileOps for SocketFile {
    fn read(&self, f: &File, out: &mut [u8], _pos: &mut u64) -> Result<usize> {
        crate::net::syscalls::sock_recv(&self.0, out, 0, f.flags() & O_NONBLOCK != 0).map(|r| r.n)
    }
    fn write(&self, f: &File, data: &[u8], _pos: &mut u64) -> Result<usize> {
        crate::net::syscalls::sock_send(&self.0, data, None, 0, f.flags() & O_NONBLOCK != 0, None).map(|n| n as usize)
    }
    fn ioctl(&self, _f: &File, cmd: u64, arg: u64) -> Result<u64> { crate::net::ioctl::ioctl(&self.0, cmd, arg) }
    fn poll(&self, _f: &File) -> PollState { crate::net::socket::poll_state(&self.0) }
    fn poll_queues(&self, _f: &File) -> Vec<PollWait> { alloc::vec![PollWait::Static(&crate::net::NET_WQ)] }
    fn release(&self, _f: &File) { crate::net::socket::close(&self.0) }
    fn seekable(&self) -> bool { false }
    fn socket(&self) -> Option<&SockRef> { Some(&self.0) }
}

struct SockInodeOps;
impl InodeOps for SockInodeOps {
    fn file_ops(&self, _inode: &InodeRef) -> Arc<dyn FileOps> { Arc::new(SocketFile(SockRef { ns: None, id: u32::MAX })) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

struct SockFs;
impl super::FileSystem for SockFs {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> { Ok(StatFs { fs_type: SOCKFS_MAGIC, bsize: 4096, namelen: 255, ..Default::default() }) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

static MNT: spin::Once<Arc<Mount>> = spin::Once::new();
static NEXT_INO: AtomicU64 = AtomicU64::new(2);

fn mnt() -> &'static Arc<Mount> {
    MNT.call_once(|| {
        let sb = SuperBlock::new(mount::anon_dev(), "sockfs", SOCKFS_MAGIC, 4096, 0, "sockfs", Box::new(SockFs));
        let meta = InodeMeta { mode: S_IFDIR | 0o755, nlink: 2, ..Default::default() };
        let root = Inode::new(&sb, 1, meta, Box::new(SockInodeOps), None);
        mount::kern_mount(sb, root)
    })
}

/// A file for a network-stack socket (closed when the file is). `flags`: O_NONBLOCK.
pub fn socket_file(s: SockRef, flags: u32) -> FileRef { new_socket_file(Arc::new(SocketFile(s)), flags) }

/// A socket file with operations `fops` (AF_UNIX sockets bring their own).
pub fn new_socket_file(fops: Arc<dyn FileOps>, flags: u32) -> FileRef {
    let m = mnt();
    let now = super::Timespec::now();
    let meta = InodeMeta { mode: S_IFSOCK | 0o777, nlink: 1, atime: now, mtime: now, ctime: now, ..Default::default() };
    let inode = Inode::new(&m.sb, NEXT_INO.fetch_add(1, Ordering::Relaxed), meta, Box::new(SockInodeOps), None);
    let d = Dentry::new_anon(&m.sb, Some(m.root.clone()), "socket", inode);
    File::new(Path { mnt: m.clone(), dentry: d }, O_RDWR | (flags & O_NONBLOCK), fops)
}
