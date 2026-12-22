//! The virtual filesystem layer.
//!
//! ```text
//!  fd table (per process)    Vec<Option<Fd>>, Fd = Arc<File> + FD_CLOEXEC
//!        |
//!  File (open file description: offset, status flags, path) --- FileOps
//!        |
//!  Path = (Mount, Dentry) ---- Dentry cache (name -> inode, negative entries, LRU)
//!                                   |
//!                               Inode --- InodeOps, AddressSpace (page cache)
//!                                   |
//!                               SuperBlock --- FileSystem (statfs, sync, umount)
//! ```
//!
//! - `inode.rs`: `Inode`, `InodeOps`, attributes.
//! - `file.rs`: `File`, `FileOps`, generic page-cache file I/O, `struct stat`.
//! - `dentry.rs`: the dentry cache.
//! - `mount.rs`: `SuperBlock`, `FileSystem`/`FileSystemType`, the mount table.
//! - `namei.rs`: path resolution.
//! - `pagecache.rs`: per-inode address spaces, readahead, writeback, reclaim.
//! - `tmpfs.rs`, `procfs.rs`, `devfs.rs`, `pipefs.rs`, `sockfs.rs`, `ext2fs.rs`: the
//!   filesystems. `chrdev.rs`: the character-device registry.
//! - `syscalls.rs`: the file system calls.
//!
//! Locking is documented in sync/mod.rs.
pub mod bdev;
pub mod chrdev;
pub mod dentry;
pub mod devfs;
pub mod epoll;
pub mod eventfd;
pub mod file;
pub mod inode;
pub mod inotify;
pub mod mount;
pub mod namei;
pub mod pagecache;
pub mod pipefs;
pub mod procfs;
pub mod rootfs;
pub mod signalfd;
pub mod sockfs;
pub mod syscalls;
pub mod timerfd;
pub mod tmpfs;

pub use dentry::{Dentry, DentryRef};
pub use file::{File, FileOps, FileRef};
pub use inode::{Inode, InodeMeta, InodeOps, InodeRef, SetAttr};
pub use mount::{FileSystem, FileSystemType, Mount, Path, SuperBlock};

pub type Result<T> = core::result::Result<T, i64>;

pub const S_IFMT: u32 = 0o170000;
pub const S_IFSOCK: u32 = 0o140000;
pub const S_IFLNK: u32 = 0o120000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFBLK: u32 = 0o060000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFCHR: u32 = 0o020000;
pub const S_IFIFO: u32 = 0o010000;
pub const S_ISUID: u32 = 0o4000;
pub const S_ISGID: u32 = 0o2000;
pub const S_ISVTX: u32 = 0o1000;
pub const S_IXGRP: u32 = 0o010;

pub fn is_dir(mode: u32) -> bool { mode & S_IFMT == S_IFDIR }
pub fn is_reg(mode: u32) -> bool { mode & S_IFMT == S_IFREG }
pub fn is_lnk(mode: u32) -> bool { mode & S_IFMT == S_IFLNK }

/// d_type values for getdents64.
pub fn dtype(mode: u32) -> u8 {
    match mode & S_IFMT {
        S_IFIFO => 1, S_IFCHR => 2, S_IFDIR => 4, S_IFBLK => 6, S_IFREG => 8, S_IFLNK => 10, S_IFSOCK => 12,
        _ => 0,
    }
}

pub const O_ACCMODE: u32 = 3;
pub const O_RDONLY: u32 = 0;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_NOCTTY: u32 = 0o400;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_NONBLOCK: u32 = 0o4000;
/// On a pipe: packet mode (each write is read by itself).
pub const O_DIRECT: u32 = 0o40000;
pub const O_DIRECTORY: u32 = 0o200000;
pub const O_NOFOLLOW: u32 = 0o400000;
pub const O_NOATIME: u32 = 0o1000000;
pub const O_CLOEXEC: u32 = 0o2000000;
pub const O_PATH: u32 = 0o10000000;
pub const O_TMPFILE: u32 = 0o20000000 | O_DIRECTORY;

pub const MAY_EXEC: u32 = 1;
pub const MAY_WRITE: u32 = 2;
pub const MAY_READ: u32 = 4;

/// Wall-clock timestamp.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timespec { pub sec: i64, pub nsec: u32 }

impl Timespec {
    pub fn now() -> Timespec {
        let ns = crate::time::realtime_ns();
        Timespec { sec: (ns / 1_000_000_000) as i64, nsec: (ns % 1_000_000_000) as u32 }
    }
    pub fn from_secs(s: i64) -> Timespec { Timespec { sec: s, nsec: 0 } }
}

/// Linux `huge_encode_dev` / `new_encode_dev` layout of a device number.
pub const fn makedev(major: u32, minor: u32) -> u64 {
    ((minor & 0xff) as u64) | ((major as u64 & 0xfff) << 8) | (((minor & !0xff) as u64) << 12) | (((major as u64) & !0xfff) << 32)
}
pub const fn major(dev: u64) -> u32 { (((dev >> 8) & 0xfff) | ((dev >> 32) & !0xfff)) as u32 }
pub const fn minor(dev: u64) -> u32 { ((dev & 0xff) | ((dev >> 12) & !0xff)) as u32 }

/// What stat() reports (filled from an inode).
#[derive(Clone, Debug, Default)]
pub struct Stat {
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u64,
    pub size: u64,
    pub blksize: u64,
    pub blocks: u64,
    pub atime: Timespec,
    pub mtime: Timespec,
    pub ctime: Timespec,
}

impl Stat {
    /// Linux x86_64 `struct stat` (144 bytes).
    pub fn to_bytes(&self) -> [u8; 144] {
        let mut b = [0u8; 144];
        let mut put = |o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());
        put(0, self.dev);
        put(8, self.ino);
        put(16, self.nlink);
        put(40, self.rdev);
        put(48, self.size);
        put(56, self.blksize);
        put(64, self.blocks);
        put(72, self.atime.sec as u64); put(80, self.atime.nsec as u64);
        put(88, self.mtime.sec as u64); put(96, self.mtime.nsec as u64);
        put(104, self.ctime.sec as u64); put(112, self.ctime.nsec as u64);
        b[24..28].copy_from_slice(&self.mode.to_le_bytes());
        b[28..32].copy_from_slice(&crate::userns::shown_uid(self.uid).to_le_bytes());
        b[32..36].copy_from_slice(&crate::userns::shown_gid(self.gid).to_le_bytes());
        b
    }

    /// Linux `struct statx` (256 bytes), everything in `STATX_BASIC_STATS` valid.
    pub fn to_statx(&self) -> [u8; 256] {
        let mut b = [0u8; 256];
        b[0..4].copy_from_slice(&0x7ffu32.to_le_bytes()); // stx_mask = STATX_BASIC_STATS
        b[4..8].copy_from_slice(&(self.blksize as u32).to_le_bytes());
        b[16..20].copy_from_slice(&(self.nlink as u32).to_le_bytes());
        b[20..24].copy_from_slice(&crate::userns::shown_uid(self.uid).to_le_bytes());
        b[24..28].copy_from_slice(&crate::userns::shown_gid(self.gid).to_le_bytes());
        b[28..30].copy_from_slice(&(self.mode as u16).to_le_bytes());
        b[32..40].copy_from_slice(&self.ino.to_le_bytes());
        b[40..48].copy_from_slice(&self.size.to_le_bytes());
        b[48..56].copy_from_slice(&self.blocks.to_le_bytes());
        let ts = |b: &mut [u8], o: usize, t: Timespec| {
            b[o..o + 8].copy_from_slice(&t.sec.to_le_bytes());
            b[o + 8..o + 12].copy_from_slice(&t.nsec.to_le_bytes());
        };
        ts(&mut b, 64, self.atime);   // stx_atime
        ts(&mut b, 80, self.ctime);   // stx_btime (we don't keep one: ctime)
        ts(&mut b, 96, self.ctime);   // stx_ctime
        ts(&mut b, 112, self.mtime);  // stx_mtime
        b[128..132].copy_from_slice(&major(self.rdev).to_le_bytes());
        b[132..136].copy_from_slice(&minor(self.rdev).to_le_bytes());
        b[136..140].copy_from_slice(&major(self.dev).to_le_bytes());
        b[140..144].copy_from_slice(&minor(self.dev).to_le_bytes());
        b
    }
}

/// statfs() result.
#[derive(Clone, Debug, Default)]
pub struct StatFs {
    pub fs_type: u64,
    pub bsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub namelen: u64,
    pub flags: u64,
}

impl StatFs {
    /// Linux x86_64 `struct statfs` (120 bytes).
    pub fn to_bytes(&self, dev: u64) -> [u8; 120] {
        let mut v = [0u64; 15];
        v[0] = self.fs_type; v[1] = self.bsize; v[2] = self.blocks; v[3] = self.bfree; v[4] = self.bavail;
        v[5] = self.files; v[6] = self.ffree;
        v[7] = (major(dev) as u64) | (minor(dev) as u64) << 32; // f_fsid
        v[8] = self.namelen; v[9] = self.bsize; v[10] = self.flags;
        let mut b = [0u8; 120];
        for (i, x) in v.iter().enumerate() { b[i * 8..i * 8 + 8].copy_from_slice(&x.to_le_bytes()); }
        b
    }
}

/// May the current process access `inode` as `mask` (MAY_READ | MAY_WRITE | MAY_EXEC)?
/// EACCES if not. Read-only filesystems are the caller's check (`check_writable`).
pub fn permission(inode: &Inode, mask: u32) -> Result<()> {
    if mask & (MAY_READ | MAY_WRITE | MAY_EXEC) == 0 { return Ok(()); }
    let (mode, uid, gid) = { let m = inode.meta.lock(); (m.mode, m.uid, m.gid) };
    crate::cred::with_file_cred(uid, gid, |c, caps| access_allowed(c, caps, mode, uid, gid, mask))
}

/// Linux's generic_permission for credentials `c` with effective capabilities `caps`
/// on a file with `mode`, `uid` and `gid`: the owner's bits if the filesystem uid owns
/// it, else the group's if it is in the file's group, else the others'. Failing that,
/// CAP_DAC_OVERRIDE allows anything but executing a file with no x bit at all, and
/// CAP_DAC_READ_SEARCH allows reading files and reading and searching directories.
pub fn access_allowed(c: &crate::cred::Cred, caps: u64, mode: u32, uid: u32, gid: u32, mask: u32) -> Result<()> {
    use crate::cred::{CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH};
    let mask = mask & (MAY_READ | MAY_WRITE | MAY_EXEC);
    let bits = if c.fsuid == uid { mode >> 6 } else if c.in_group(gid) { mode >> 3 } else { mode } & 7;
    if mask & !bits == 0 { return Ok(()); }
    let dir = is_dir(mode);
    if caps & 1 << CAP_DAC_OVERRIDE != 0 && (mask & MAY_EXEC == 0 || dir || mode & 0o111 != 0) { return Ok(()); }
    if caps & 1 << CAP_DAC_READ_SEARCH != 0 && (mask == MAY_READ || dir && mask & MAY_WRITE == 0) { return Ok(()); }
    Err(crate::syscall::errno::EACCES)
}

/// Does the current process own `inode`, or have CAP_FOWNER (Linux's
/// inode_owner_or_capable)? Changing modes and times, O_NOATIME and the sticky bit go by it.
pub fn owner_or_capable(inode: &Inode) -> bool {
    let (uid, gid) = { let m = inode.meta.lock(); (m.uid, m.gid) };
    crate::cred::with_file_cred(uid, gid, |c, caps| c.fsuid == uid || caps & 1 << crate::cred::CAP_FOWNER != 0)
}

/// Is the current process in group `gid` (to be the group of a file owned by `uid`), or
/// has CAP_FSETID? Otherwise chmod and file creation drop the set-group-ID bit.
pub fn in_group_or_fsetid(uid: u32, gid: u32) -> bool {
    crate::cred::with_file_cred(uid, gid, |c, caps| c.in_group(gid) || caps & 1 << crate::cred::CAP_FSETID != 0)
}

/// A write or truncation by someone without CAP_FSETID clears the set-user-ID bit, and
/// the set-group-ID bit of a group-executable file (Linux's file_remove_privs). Called
/// with the inode lock held.
pub fn kill_suid(inode: &InodeRef) -> Result<()> {
    let mode = inode.mode();
    if !is_reg(mode) { return Ok(()); }
    let mut kill = mode & S_ISUID;
    if mode & (S_ISGID | S_IXGRP) == S_ISGID | S_IXGRP { kill |= S_ISGID; }
    let (uid, gid) = { let m = inode.meta.lock(); (m.uid, m.gid) };
    if kill == 0 || crate::cred::with_file_cred(uid, gid, |_, caps| caps & 1 << crate::cred::CAP_FSETID != 0) { return Ok(()); }
    inode.ops.setattr(inode, &SetAttr { mode: Some(mode & !kill), ..Default::default() })
}

/// The root path of the current process (the global root for kernel threads).
pub fn current_root() -> Path {
    crate::process::with_current(|p| p.fs.as_ref().map(|f| f.lock().root.clone())).unwrap_or_else(mount::root_path)
}

/// The current working directory of the current process.
pub fn current_cwd() -> Path {
    crate::process::with_current(|p| p.fs.as_ref().map(|f| f.lock().cwd.clone())).unwrap_or_else(mount::root_path)
}

/// A process's filesystem context: its root and working directory (as paths, i.e.
/// mount + dentry references, never strings).
#[derive(Clone)]
pub struct FsContext { pub root: Path, pub cwd: Path }

impl FsContext {
    pub fn initial() -> FsContext { FsContext { root: mount::root_path(), cwd: mount::root_path() } }
}
