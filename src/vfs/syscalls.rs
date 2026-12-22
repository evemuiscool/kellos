//! The file system calls, on top of the VFS.
//!
//! Descriptors: a per-process table of slots, each an `Arc<File>` plus FD_CLOEXEC.
//! dup/dup2/dup3/F_DUPFD and fork share the open file description (offset, status
//! flags); open() makes a new one. Every *at call resolves relative paths from its
//! dirfd (AT_FDCWD: the cwd), absolute ones from the process root.
//!
//! Locks: none are held across the user-memory copies here except a file's own `pos`
//! mutex (sleeping) and the inode lock inside writes, both of which may be held while
//! faulting on user memory.
use super::file::{File, PollWait, SEEK_CUR};
use super::mount::{self, Path};
use super::namei::{self, EMPTY, FOLLOW};
use super::{FileRef, InodeRef, Result, SetAttr, Stat, Timespec};
use super::{O_CLOEXEC, O_NONBLOCK, O_RDONLY, O_WRONLY};
use crate::process::{self, Fd};
use crate::syscall::errno::*;
use crate::syscall::{check_user, copy_from_user, copy_to_user, nr, read_cstr, read_user, user_bytes, write_user};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const AT_FDCWD: i64 = -100;
pub const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
pub const AT_REMOVEDIR: u64 = 0x200;
pub const AT_EACCESS: u64 = 0x200;
pub const AT_SYMLINK_FOLLOW: u64 = 0x400;
pub const AT_NO_AUTOMOUNT: u64 = 0x800;
pub const AT_EMPTY_PATH: u64 = 0x1000;
pub const MAX_FDS: usize = 1024;

pub type SysResult = core::result::Result<u64, i64>;

// ---------------- descriptors ----------------

/// `fd` as Linux reads it: an `int`/`unsigned int`, so only the low 32 bits of the
/// register count (glibc leaves the high half undefined).
pub fn get_file(fd: u64) -> Result<FileRef> {
    let fd = fd as u32;
    process::with_current(|p| p.fds.lock().get(fd as usize).and_then(|f| f.as_ref()).map(|f| f.file.clone()).ok_or(EBADF))
}

/// Put `file` in the lowest free slot >= `min`.
pub fn install_fd(file: FileRef, cloexec: bool, min: usize) -> SysResult {
    let fds = process::with_current(|p| p.fds.clone());
    let mut t = fds.lock();
    let i = (min..MAX_FDS).find(|&i| i >= t.len() || t[i].is_none()).ok_or(EMFILE)?;
    if i >= t.len() { t.resize_with(i + 1, || None); }
    t[i] = Some(Fd { file, cloexec });
    Ok(i as u64)
}

/// Put `file` in slot `fd`, which the caller reserved, keeping its close-on-exec flag.
pub fn replace_fd(fd: usize, file: FileRef) {
    let old = process::with_current(|p| match p.fds.lock().get_mut(fd) {
        Some(Some(f)) => core::mem::replace(&mut f.file, file),
        _ => file, // closed meanwhile (by another thread): the new file just goes away
    });
    drop(old);
}

fn dup_into(old: u64, new: Option<u64>, cloexec: bool) -> SysResult {
    let file = get_file(old)?;
    match new {
        None => install_fd(file, cloexec, 0),
        Some(n) => {
            if n as usize >= MAX_FDS { return Err(EBADF); }
            let old = process::with_current(|p| {
                let mut t = p.fds.lock();
                if t.len() <= n as usize { t.resize_with(n as usize + 1, || None); }
                t[n as usize].replace(Fd { file, cloexec })
            });
            drop(old); // outside the scheduler lock: closing may do I/O
            Ok(n)
        }
    }
}

pub fn sys_close(fd: u64) -> SysResult {
    let old = process::with_current(|p| match p.fds.lock().get_mut(fd as usize) {
        Some(slot @ Some(_)) => Ok(slot.take()),
        _ => Err(EBADF),
    })?;
    drop(old);
    Ok(0)
}

/// close_range(first, last, flags): close the descriptors, or mark them close-on-exec;
/// CLOSE_RANGE_UNSHARE: in a table of our own.
fn sys_close_range(first: u64, last: u64, flags: u64) -> SysResult {
    const UNSHARE: u32 = 2;
    const CLOEXEC: u32 = 4;
    let (first, last, flags) = (first as u32 as usize, last as u32 as usize, flags as u32);
    if flags & !(UNSHARE | CLOEXEC) != 0 || first > last { return Err(EINVAL); }
    if flags & UNSHARE != 0 { process::unshare_files(); }
    let mut closed = Vec::new();
    process::with_current(|p| for slot in p.fds.lock().iter_mut().take(last.saturating_add(1)).skip(first) {
        if flags & CLOEXEC == 0 { closed.extend(slot.take()); } else if let Some(f) = slot { f.cloexec = true; }
    });
    drop(closed); // outside the locks: closing may do I/O
    Ok(0)
}

/// The network-stack id of the socket on `fd`.
pub fn socket_of(fd: u64) -> Result<crate::net::SockRef> { get_file(fd)?.fops.socket().cloned().ok_or(ENOTSOCK) }

// ---------------- paths ----------------

fn root() -> Path { super::current_root() }

/// Where a relative path given with `dirfd` starts.
fn start_dir(dirfd: i64) -> Result<Path> {
    // dirfd is an int: glibc passes AT_FDCWD as 0xffffff9c, the high half zero.
    if dirfd as i32 as i64 == AT_FDCWD { return Ok(super::current_cwd()); }
    let f = get_file(dirfd as u64)?;
    Ok(f.path.clone())
}

/// (start directory, path string) of a (dirfd, user path) pair. The dirfd must be a
/// directory only if the path is relative and not empty.
fn at(dirfd: i64, ptr: u64) -> Result<(Path, String)> {
    let path = read_cstr(ptr, namei::PATH_MAX)?;
    if path.starts_with('/') { return Ok((super::current_cwd(), path)); }
    let start = start_dir(dirfd)?;
    if !path.is_empty() && !start.inode().is_dir() { return Err(ENOTDIR); }
    Ok((start, path))
}

/// Resolve (dirfd, path) with AT_* `flags`.
fn lookup_at(dirfd: i64, ptr: u64, flags: u64, follow_default: bool) -> Result<Path> {
    let (start, path) = at(dirfd, ptr)?;
    let mut f = 0;
    if follow_default && flags & AT_SYMLINK_NOFOLLOW == 0 || flags & AT_SYMLINK_FOLLOW != 0 { f |= FOLLOW; }
    if flags & AT_EMPTY_PATH != 0 { f |= EMPTY; }
    namei::lookup_path(&root(), &start, &path, f)
}

/// stat() of an inode with the VFS-level fields filled in.
pub fn getattr(i: &InodeRef) -> Result<Stat> {
    let mut st = i.ops.getattr(i)?;
    st.dev = i.sb.dev;
    st.ino = i.ino;
    if st.blksize == 0 { st.blksize = 4096; }
    if st.nlink == 0 && i.is_dir() { st.nlink = 0; }
    Ok(st)
}

// ---------------- dispatch ----------------

/// The file system calls: `None` for numbers that aren't one of them.
pub fn dispatch(n: u64, a: [u64; 6]) -> Option<SysResult> {
    let [a0, a1, a2, a3, a4, a5] = a;
    Some(match n {
        nr::READ => sys_read(a0, a1, a2),
        nr::WRITE => sys_write(a0, a1, a2),
        nr::READV => sys_readv(a0, a1, a2, None),
        nr::WRITEV => sys_writev(a0, a1, a2, None),
        nr::PREADV => sys_readv(a0, a1, a2, Some(a3)),
        nr::PWRITEV => sys_writev(a0, a1, a2, Some(a3)),
        nr::PREAD64 => sys_pread(a0, a1, a2, a3),
        nr::PWRITE64 => sys_pwrite(a0, a1, a2, a3),
        nr::OPEN => sys_openat(AT_FDCWD, a0, a1, a2),
        nr::CREAT => sys_openat(AT_FDCWD, a0, (super::O_CREAT | O_WRONLY | super::O_TRUNC) as u64, a1),
        nr::OPENAT => sys_openat(a0 as i64, a1, a2, a3),
        nr::CLOSE => sys_close(a0),
        nr::STAT => sys_fstatat(AT_FDCWD, a0, a1, 0),
        nr::LSTAT => sys_fstatat(AT_FDCWD, a0, a1, AT_SYMLINK_NOFOLLOW),
        nr::FSTAT => get_file(a0).and_then(|f| getattr(&f.inode)).and_then(|st| put(a1, &st.to_bytes())),
        nr::NEWFSTATAT => sys_fstatat(a0 as i64, a1, a2, a3),
        nr::STATX => sys_statx(a0 as i64, a1, a2, a4),
        nr::LSEEK => get_file(a0).and_then(|f| f.lseek(a1 as i64, a2 as u32)),
        nr::GETDENTS64 => sys_getdents64(a0, a1, a2),
        nr::ACCESS => sys_faccessat(AT_FDCWD, a0, a1, 0),
        nr::FACCESSAT => sys_faccessat(a0 as i64, a1, a2, 0),
        nr::FACCESSAT2 => sys_faccessat(a0 as i64, a1, a2, a3),
        nr::DUP => dup_into(a0, None, false),
        nr::DUP2 => if a0 == a1 { get_file(a0).map(|_| a1) } else { dup_into(a0, Some(a1), false) },
        nr::DUP3 => {
            if a0 == a1 || a2 as u32 & !O_CLOEXEC != 0 { Err(EINVAL) } else { dup_into(a0, Some(a1), a2 as u32 & O_CLOEXEC != 0) }
        }
        nr::FCNTL => sys_fcntl(a0, a1, a2),
        nr::GETCWD => sys_getcwd(a0, a1),
        nr::CHDIR => sys_chdir_path(lookup_at(AT_FDCWD, a0, 0, true)),
        nr::FCHDIR => sys_chdir_path(get_file(a0).map(|f| f.path.clone())),
        nr::CHROOT => sys_chroot(a0),
        nr::PIVOT_ROOT => sys_pivot_root(a0, a1),
        nr::CLOSE_RANGE => sys_close_range(a0, a1, a2),
        nr::MKDIR => sys_mkdirat(AT_FDCWD, a0, a1),
        nr::MKDIRAT => sys_mkdirat(a0 as i64, a1, a2),
        nr::MKNOD => sys_mknodat(AT_FDCWD, a0, a1, a2),
        nr::MKNODAT => sys_mknodat(a0 as i64, a1, a2, a3),
        nr::RMDIR => at(AT_FDCWD, a0).and_then(|(s, p)| namei::rmdir(&root(), &s, &p)).map(|_| 0),
        nr::UNLINK => at(AT_FDCWD, a0).and_then(|(s, p)| namei::unlink(&root(), &s, &p)).map(|_| 0),
        nr::UNLINKAT => sys_unlinkat(a0 as i64, a1, a2),
        nr::RENAME => sys_renameat2(AT_FDCWD, a0, AT_FDCWD, a1, 0),
        nr::RENAMEAT => sys_renameat2(a0 as i64, a1, a2 as i64, a3, 0),
        nr::RENAMEAT2 => sys_renameat2(a0 as i64, a1, a2 as i64, a3, a4 as u32),
        nr::LINK => sys_linkat(AT_FDCWD, a0, AT_FDCWD, a1, 0),
        nr::LINKAT => sys_linkat(a0 as i64, a1, a2 as i64, a3, a4),
        nr::SYMLINK => sys_symlinkat(a0, AT_FDCWD, a1),
        nr::SYMLINKAT => sys_symlinkat(a0, a1 as i64, a2),
        nr::READLINK => sys_readlinkat(AT_FDCWD, a0, a1, a2),
        nr::READLINKAT => sys_readlinkat(a0 as i64, a1, a2, a3),
        nr::CHMOD => sys_chmod(lookup_at(AT_FDCWD, a0, 0, true), a1),
        nr::FCHMOD => sys_chmod(get_file(a0).map(|f| f.path.clone()), a1),
        nr::FCHMODAT => sys_chmod(lookup_at(a0 as i64, a1, a3, true), a2),
        nr::CHOWN => sys_chown(lookup_at(AT_FDCWD, a0, 0, true), a1, a2),
        nr::LCHOWN => sys_chown(lookup_at(AT_FDCWD, a0, AT_SYMLINK_NOFOLLOW, true), a1, a2),
        nr::FCHOWN => sys_chown(get_file(a0).map(|f| f.path.clone()), a1, a2),
        nr::FCHOWNAT => sys_chown(lookup_at(a0 as i64, a1, a4, true), a2, a3),
        nr::UTIME => sys_utime(a0, a1),
        nr::UTIMES => sys_utimes(AT_FDCWD, a0, a1),
        nr::FUTIMESAT => sys_utimes(a0 as i64, a1, a2),
        nr::UTIMENSAT => sys_utimensat(a0 as i64, a1, a2, a3),
        nr::TRUNCATE => lookup_at(AT_FDCWD, a0, 0, true).and_then(|p| sys_truncate(&p, a1)).map(|_| 0),
        nr::FTRUNCATE => sys_ftruncate(a0, a1),
        nr::FALLOCATE => sys_fallocate(a0, a1, a2, a3),
        nr::FSYNC => get_file(a0).and_then(|f| f.fsync(false)).map(|_| 0),
        nr::FDATASYNC => get_file(a0).and_then(|f| f.fsync(true)).map(|_| 0),
        nr::SYNC => { let _ = mount::sync_all(); crate::block::flush_all(); Ok(0) }
        nr::SYNCFS => get_file(a0).and_then(|f| f.inode.sb.sync(true)).map(|_| 0),
        nr::STATFS => lookup_at(AT_FDCWD, a0, 0, true).and_then(|p| sys_statfs(&p, a1)),
        nr::FSTATFS => get_file(a0).and_then(|f| sys_statfs(&f.path, a1)),
        nr::MOUNT => sys_mount(a0, a1, a2, a3, a4),
        nr::UMOUNT2 => sys_umount2(a0, a1),
        nr::SWAPON => sys_swapon(a0, a1),
        nr::SWAPOFF => sys_swapoff(a0),
        nr::PIPE => sys_pipe2(a0, 0),
        nr::PIPE2 => sys_pipe2(a0, a1),
        nr::EVENTFD => sys_eventfd2(a0, 0),
        nr::EVENTFD2 => sys_eventfd2(a0, a1),
        nr::MEMFD_CREATE => sys_memfd_create(a0, a1),
        nr::TIMERFD_CREATE => sys_timerfd_create(a0, a1),
        nr::TIMERFD_SETTIME => sys_timerfd_settime(a0, a1, a2, a3),
        nr::TIMERFD_GETTIME => sys_timerfd_gettime(a0, a1),
        nr::SIGNALFD => sys_signalfd4(a0, a1, a2, 0),
        nr::SIGNALFD4 => sys_signalfd4(a0, a1, a2, a3),
        nr::INOTIFY_INIT => sys_inotify_init1(0),
        nr::INOTIFY_INIT1 => sys_inotify_init1(a0),
        nr::INOTIFY_ADD_WATCH => sys_inotify_add_watch(a0, a1),
        nr::INOTIFY_RM_WATCH => get_file(a0).and_then(|f| super::inotify::ino(&f)).map(|_| 0),
        nr::IOCTL => sys_ioctl(a0, a1, a2),
        nr::FLOCK => get_file(a0).map(|_| 0), // advisory locks: accepted, not enforced
        nr::SENDFILE => sys_sendfile(a0, a1, a2, a3),
        nr::POLL => sys_poll(a0, a1, if (a2 as i32) < 0 { None } else { Some(a2 as i32 as u64) }), // int timeout
        nr::PPOLL => {
            let t = if a2 == 0 { None } else { match read_user::<[u64; 2]>(a2) { Ok(ts) => match crate::syscall::timespec_ns(ts) { Ok(ns) => Some(ns.div_ceil(1_000_000)), Err(e) => return Some(Err(e)) }, Err(e) => return Some(Err(e)) } };
            let mask = match read_sigmask(a3, a4) { Ok(m) => m, Err(e) => return Some(Err(e)) };
            with_sigmask(mask, || sys_poll(a0, a1, t))
        }
        nr::SELECT | nr::PSELECT6 => {
            let t = if a4 == 0 { None } else {
                match read_user::<[u64; 2]>(a4) {
                    Ok(t) => {
                        let ms = if n == nr::SELECT { crate::syscall::timeval_us(t).map(|us| us.div_ceil(1000)) }
                                 else { crate::syscall::timespec_ns(t).map(|ns| ns.div_ceil(1_000_000)) };
                        match ms { Ok(ms) => Some(ms), Err(e) => return Some(Err(e)) }
                    }
                    Err(e) => return Some(Err(e)),
                }
            };
            // pselect6's sixth argument points at the mask's address and size.
            let mask = if n == nr::SELECT || a5 == 0 { Ok(None) } else {
                read_user::<[u64; 2]>(a5).and_then(|[p, size]| read_sigmask(p, size))
            };
            let mask = match mask { Ok(m) => m, Err(e) => return Some(Err(e)) };
            with_sigmask(mask, || sys_select(a0, a1, a2, a3, t))
        }
        _ => return None,
    })
}

fn put(ptr: u64, bytes: &[u8]) -> SysResult {
    copy_to_user(ptr, bytes)?;
    Ok(0)
}

// ---------------- read / write ----------------

/// The kernel never holds a reference into user memory (another thread may unmap it):
/// reads and writes go through a kernel buffer of at most this much at a time.
const CHUNK: usize = 256 * 1024;

/// The most one read/write/sendfile moves (Linux's MAX_RW_COUNT: 2 GiB less a page);
/// asking for more is not an error, the call is just short.
pub(crate) const MAX_RW_COUNT: u64 = 0x7fff_f000;

/// Between chunks of a long copy: give up the CPU if asked to, and stop (with what is
/// done so far) if the task is being killed: /dev/zero -> /dev/null moves 2 GiB a call.
fn copy_should_stop() -> bool {
    crate::process::cond_resched();
    crate::process::fatal_signal_pending()
}

/// Read up to `len` bytes to user memory at `buf` by calling `read(kbuf, done)` a
/// chunk at a time. Only `more` files (regular files and block devices, where reading
/// again can't block) are read past a first full chunk; others return short.
pub(crate) fn read_to_user(buf: u64, len: u64, more: bool, mut read: impl FnMut(&mut [u8], u64) -> Result<usize>) -> SysResult {
    let len = len.min(MAX_RW_COUNT);
    check_user(buf, len, true)?;
    let mut k = alloc::vec![0u8; (len as usize).min(CHUNK)];
    let mut done = 0u64;
    loop {
        if done > 0 && copy_should_stop() { break; }
        let want = ((len - done) as usize).min(k.len());
        let n = match read(&mut k[..want], done) { Ok(n) => n, Err(e) if done == 0 => return Err(e), Err(_) => break };
        if let Err(e) = copy_to_user(buf + done, &k[..n]) { return if done == 0 { Err(e) } else { Ok(done) }; }
        done += n as u64;
        if n < want || done == len || !more { break; }
    }
    Ok(done)
}

/// Write `len` bytes of user memory at `buf` by calling `write(kbuf, done)` a chunk
/// at a time, stopping at a short write.
pub(crate) fn write_from_user(buf: u64, len: u64, mut write: impl FnMut(&[u8], u64) -> Result<usize>) -> SysResult {
    let len = len.min(MAX_RW_COUNT);
    check_user(buf, len, false)?;
    let mut k = alloc::vec![0u8; (len as usize).min(CHUNK)];
    let mut done = 0u64;
    loop {
        if done > 0 && copy_should_stop() { break; }
        let want = ((len - done) as usize).min(k.len());
        if let Err(e) = copy_from_user(&mut k[..want], buf + done) { return if done == 0 { Err(e) } else { Ok(done) }; }
        let n = match write(&k[..want], done) { Ok(n) => n, Err(e) if done == 0 => return Err(e), Err(_) => break };
        done += n as u64;
        if n < want || done == len { break; }
    }
    Ok(done)
}

/// Reading `f` again after a full read can't block.
fn rereadable(f: &File) -> bool {
    let fmt = f.inode.meta.lock().mode & super::S_IFMT;
    f.fops.seekable() && (fmt == super::S_IFREG || fmt == super::S_IFBLK)
}

fn sys_read(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = get_file(fd)?;
    read_to_user(buf, len, rereadable(&f), |k, _| f.read(k))
}

fn sys_write(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = get_file(fd)?;
    write_from_user(buf, len, |k, _| f.write(k))
}

/// The (base, length) pairs of readv/writev. Like Linux: a negative length is EINVAL,
/// and lengths are cut so that they add up to at most MAX_RW_COUNT.
fn iovecs(iov: u64, cnt: u64) -> Result<Vec<(u64, u64)>> {
    if cnt > 1024 { return Err(EINVAL); }
    let mut left = MAX_RW_COUNT;
    (0..cnt).map(|i| {
        let [base, len] = read_user::<[u64; 2]>(iov + i * 16)?;
        if (len as i64) < 0 { return Err(EINVAL); }
        let len = len.min(left);
        left -= len;
        Ok((base, len))
    }).collect()
}

fn sys_readv(fd: u64, iov: u64, cnt: u64, off: Option<u64>) -> SysResult {
    if off.is_some_and(|o| (o as i64) < 0) { return Err(EINVAL); }
    let f = get_file(fd)?;
    let mut total = 0u64;
    for (base, len) in iovecs(iov, cnt)? {
        if len == 0 { continue; }
        let more = rereadable(&f);
        let r = read_to_user(base, len, more, |k, d| match off { Some(o) => f.pread(k, o + total + d), None => f.read(k) });
        let n = match r { Ok(n) => n, Err(e) if total == 0 => return Err(e), Err(_) => break };
        total += n;
        if n < len { break; }
    }
    Ok(total)
}

fn sys_writev(fd: u64, iov: u64, cnt: u64, off: Option<u64>) -> SysResult {
    if off.is_some_and(|o| (o as i64) < 0) { return Err(EINVAL); }
    let f = get_file(fd)?;
    let v = iovecs(iov, cnt)?;
    // One write for the whole vector when it is small (atomic for pipes and O_APPEND).
    let total_len: u64 = v.iter().map(|x| x.1).sum();
    if v.len() > 1 && total_len <= 64 * 1024 {
        let mut data = Vec::with_capacity(total_len as usize);
        for (b, l) in &v { data.extend_from_slice(&user_bytes(*b, *l)?); }
        return match off { Some(o) => f.pwrite(&data, o), None => f.write(&data) }.map(|n| n as u64);
    }
    let mut total = 0u64;
    for (base, len) in v {
        let r = write_from_user(base, len, |k, d| match off { Some(o) => f.pwrite(k, o + total + d), None => f.write(k) });
        let n = match r { Ok(n) => n, Err(e) if total == 0 => return Err(e), Err(_) => break };
        total += n;
        if n < len { break; }
    }
    Ok(total)
}

fn sys_pread(fd: u64, buf: u64, len: u64, off: u64) -> SysResult {
    if (off as i64) < 0 { return Err(EINVAL); }
    let f = get_file(fd)?;
    read_to_user(buf, len, rereadable(&f), |k, d| f.pread(k, off + d))
}

fn sys_pwrite(fd: u64, buf: u64, len: u64, off: u64) -> SysResult {
    if (off as i64) < 0 { return Err(EINVAL); }
    let f = get_file(fd)?;
    write_from_user(buf, len, |k, d| f.pwrite(k, off + d))
}

fn sys_sendfile(out_fd: u64, in_fd: u64, offp: u64, count: u64) -> SysResult {
    let input = get_file(in_fd)?;
    let output = get_file(out_fd)?;
    let mut off = if offp != 0 { Some(read_user::<u64>(offp)?) } else { None };

    if off.is_some_and(|o| (o as i64) < 0) { return Err(EINVAL); }
    // Not past the largest offset (the end position must not wrap).
    let count = count.min(MAX_RW_COUNT).min(i64::MAX as u64 - off.unwrap_or(0));

    let mut buf = alloc::vec![0u8; 64 * 1024];
    let mut done = 0u64;
    while done < count {
        if done > 0 && copy_should_stop() { break; }
        let want = ((count - done) as usize).min(buf.len());
        let r = match off { Some(o) => input.pread(&mut buf[..want], o), None => input.read(&mut buf[..want]) };
        let n = match r { Ok(n) => n, Err(e) if done == 0 => return Err(e), Err(_) => break };
        if n == 0 { break; }
        let w = match output.write(&buf[..n]) { Ok(w) => w, Err(e) if done == 0 => return Err(e), Err(_) => break };
        done += w as u64;
        if let Some(o) = off.as_mut() { *o += w as u64; }
        if w < n {
            // Give back what wasn't written.
            if off.is_none() { let _ = input.lseek(-((n - w) as i64), SEEK_CUR); }
            break;
        }
        // A short read (a tty line, a pipe, a socket, end of file) ends the call, like
        // read(): reading on could block, or swallow an end-of-file (^D on a tty).
        if n < want { break; }
    }
    if let (Some(o), true) = (off, offp != 0) { write_user(offp, o)?; }
    Ok(done)
}

// ---------------- open / stat ----------------

fn sys_openat(dirfd: i64, path: u64, flags: u64, mode: u64) -> SysResult {
    let flags = flags as u32;
    if flags & super::O_TMPFILE == super::O_TMPFILE { return Err(EOPNOTSUPP); }
    let (start, p) = at(dirfd, path)?;
    if p.is_empty() { return Err(ENOENT); }
    let f = namei::open(&root(), &start, &p, flags, mode as u32)?;
    install_fd(f, flags & O_CLOEXEC != 0, 0)
}

fn sys_fstatat(dirfd: i64, path: u64, buf: u64, flags: u64) -> SysResult {
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH | AT_NO_AUTOMOUNT) != 0 { return Err(EINVAL); }
    let p = lookup_at(dirfd, path, flags, true)?;
    put(buf, &getattr(&p.inode())?.to_bytes())
}

fn sys_statx(dirfd: i64, path: u64, flags: u64, buf: u64) -> SysResult {
    let p = lookup_at(dirfd, path, flags & (AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH), true)?;
    put(buf, &getattr(&p.inode())?.to_statx())
}

/// access/faccessat/faccessat2: checked with the real uid and gid (and, for a real uid
/// other than 0, no capabilities) unless AT_EACCESS, like Linux: the lookup too.
fn sys_faccessat(dirfd: i64, path: u64, mode: u64, flags: u64) -> SysResult {
    const W_OK: u64 = 2;
    if mode & !7 != 0 { return Err(EINVAL); }
    if flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL); }
    let check = || -> SysResult {
        let p = lookup_at(dirfd, path, flags & (AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH), true)?;
        let i = p.inode();
        if mode & W_OK != 0 && (i.is_reg() || i.is_dir() || i.is_lnk()) {
            p.check_writable()?;
        }
        super::permission(&i, mode as u32)?;
        Ok(0)
    };
    if flags & AT_EACCESS != 0 { return check(); }
    // Borrow the real ids as the filesystem ones for the check, then put them back.
    let saved = process::with_current(|p| {
        let old = (p.cred.fsuid, p.cred.fsgid, p.caps[0]);
        p.cred.fsuid = p.cred.uid;
        p.cred.fsgid = p.cred.gid;
        p.caps[0] = if p.cred.is_root(p.cred.uid) { p.caps[1] } else { 0 };
        old
    });
    let r = check();
    process::with_current(|p| { (p.cred.fsuid, p.cred.fsgid, p.caps[0]) = saved; });
    r
}

fn sys_getdents64(fd: u64, buf: u64, len: u64) -> SysResult {
    let f = get_file(fd)?;
    if !f.inode.is_dir() { return Err(ENOTDIR); }
    check_user(buf, len, true)?;
    let mut out = alloc::vec![0u8; (len as usize).min(CHUNK)];
    let mut used = 0usize;
    let mut too_small = false;
    let mut pos = f.pos.lock();
    f.fops.readdir(&f, &mut pos, &mut |name, ino, t, next| {
        let reclen = (19 + name.len() + 1 + 7) & !7;
        if used + reclen > out.len() { too_small = used == 0; return false; }
        let rec = &mut out[used..used + reclen];
        rec.fill(0);
        rec[0..8].copy_from_slice(&ino.to_le_bytes());
        rec[8..16].copy_from_slice(&next.to_le_bytes());
        rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
        rec[18] = t;
        rec[19..19 + name.len()].copy_from_slice(name.as_bytes());
        used += reclen;
        true
    })?;
    if too_small { return Err(EINVAL); }
    copy_to_user(buf, &out[..used])?;
    Ok(used as u64)
}

// ---------------- fcntl / ioctl ----------------

fn sys_fcntl(fd: u64, cmd: u64, arg: u64) -> SysResult {
    const F_DUPFD: u64 = 0; const F_GETFD: u64 = 1; const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3; const F_SETFL: u64 = 4; const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_GETLK: u64 = 5; const F_SETLK: u64 = 6; const F_SETLKW: u64 = 7;
    const F_OFD_GETLK: u64 = 36; const F_OFD_SETLK: u64 = 37; const F_OFD_SETLKW: u64 = 38;
    const F_GETPIPE_SZ: u64 = 1032; const F_SETPIPE_SZ: u64 = 1031;
    const F_ADD_SEALS: u64 = 1033; const F_GET_SEALS: u64 = 1034;
    let file = get_file(fd)?;
    match cmd {
        F_DUPFD => install_fd(file, false, arg as usize),
        F_DUPFD_CLOEXEC => install_fd(file, true, arg as usize),
        F_GETFD => process::with_current(|p| Ok(p.fds.lock().get(fd as usize).and_then(|f| f.as_ref()).map(|f| f.cloexec as u64).unwrap_or(0))),
        F_SETFD => process::with_current(|p| { if let Some(Some(f)) = p.fds.lock().get_mut(fd as usize) { f.cloexec = arg & 1 != 0; } Ok(0) }),
        F_GETFL => Ok(file.flags() as u64),
        F_SETFL => { file.set_status_flags(arg as u32); Ok(0) }
        // Advisory record locks (SQLite, dbm...): not enforced. F_GETLK always reports
        // "unlocked" (l_type = F_UNLCK), set/wait always succeed.
        F_GETLK | F_OFD_GETLK => { write_user(arg, 2u16)?; Ok(0) }
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => Ok(0),
        F_GETPIPE_SZ | F_SETPIPE_SZ => Ok(crate::pipe::CAPACITY as u64),
        F_ADD_SEALS => super::tmpfs::add_seals(&file.inode, arg as u32, file.flags() & 3 != super::O_RDONLY).map(|_| 0),
        F_GET_SEALS => super::tmpfs::get_seals(&file.inode).map(|s| s as u64),
        _ => Err(EINVAL),
    }
}

fn sys_ioctl(fd: u64, cmd: u64, arg: u64) -> SysResult {
    // The command is an unsigned int (Linux's ioctl(2)); musl passes an int, so
    // 0x80081272 (BLKGETSIZE64) arrives sign-extended.
    let cmd = cmd & 0xFFFF_FFFF;
    const FIONBIO: u64 = 0x5421;
    const FIONCLEX: u64 = 0x5450;
    const FIOCLEX: u64 = 0x5451;
    let f = get_file(fd)?;
    match cmd {
        FIONBIO => {
            let on: u32 = read_user(arg)?;
            let fl = f.flags();
            f.set_status_flags(if on != 0 { fl | O_NONBLOCK } else { fl & !O_NONBLOCK });
            Ok(0)
        }
        FIOCLEX | FIONCLEX => process::with_current(|p| {
            if let Some(Some(x)) = p.fds.lock().get_mut(fd as usize) { x.cloexec = cmd == FIOCLEX; }
            Ok(0)
        }),
        _ => f.fops.ioctl(&f, cmd, arg),
    }
}

// ---------------- directories ----------------

fn sys_getcwd(buf: u64, size: u64) -> SysResult {
    let c = namei::getcwd()?;
    if (c.len() + 1) as u64 > size { return Err(ERANGE); }
    let mut out = alloc::vec![0u8; c.len() + 1];
    out[..c.len()].copy_from_slice(c.as_bytes());
    copy_to_user(buf, &out)?;
    Ok(c.len() as u64 + 1)
}

fn sys_chdir_path(p: Result<Path>) -> SysResult {
    let p = p?;
    if !p.inode().is_dir() { return Err(ENOTDIR); }
    super::permission(&p.inode(), super::MAY_EXEC)?;
    let old = process::with_current(|pr| pr.fs.as_ref().map(|f| core::mem::replace(&mut f.lock().cwd, p)));
    drop(old); // outside the scheduler lock
    Ok(0)
}

fn sys_chroot(path: u64) -> SysResult {
    let p = lookup_at(AT_FDCWD, path, 0, true)?;
    if !p.inode().is_dir() { return Err(ENOTDIR); }
    super::permission(&p.inode(), super::MAY_EXEC)?;
    if !process::with_current(|p| p.caps[0] & 1 << crate::cred::CAP_SYS_CHROOT != 0) { return Err(EPERM); }
    let old = process::with_current(|pr| pr.fs.as_ref().map(|f| core::mem::replace(&mut f.lock().root, p)));
    drop(old);
    Ok(0)
}

fn sys_mkdirat(dirfd: i64, path: u64, mode: u64) -> SysResult {
    let (s, p) = at(dirfd, path)?;
    namei::mkdir(&root(), &s, &p, mode as u32).map(|_| 0)
}

fn sys_mknodat(dirfd: i64, path: u64, mode: u64, dev: u64) -> SysResult {
    let (s, p) = at(dirfd, path)?;
    // Our userland passes Linux's 32-bit dev_t encoding (glibc/musl makedev).
    namei::mknod(&root(), &s, &p, mode as u32, dev).map(|_| 0)
}

fn sys_unlinkat(dirfd: i64, path: u64, flags: u64) -> SysResult {
    if flags & !AT_REMOVEDIR != 0 { return Err(EINVAL); }
    let (s, p) = at(dirfd, path)?;
    if flags & AT_REMOVEDIR != 0 { namei::rmdir(&root(), &s, &p) } else { namei::unlink(&root(), &s, &p) }.map(|_| 0)
}

fn sys_renameat2(od: i64, old: u64, nd: i64, new: u64, flags: u32) -> SysResult {
    let (os, op) = at(od, old)?;
    let (ns, np) = at(nd, new)?;
    namei::rename(&root(), &os, &op, &ns, &np, flags).map(|_| 0)
}

fn sys_linkat(od: i64, old: u64, nd: i64, new: u64, flags: u64) -> SysResult {
    if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH) != 0 { return Err(EINVAL); }
    let src = lookup_at(od, old, flags, false)?;
    let (ns, np) = at(nd, new)?;
    namei::link(&root(), &src, &ns, &np).map(|_| 0)
}

fn sys_symlinkat(target: u64, nd: i64, new: u64) -> SysResult {
    let t = read_cstr(target, namei::PATH_MAX)?;
    let (ns, np) = at(nd, new)?;
    namei::symlink(&root(), &ns, &t, &np).map(|_| 0)
}

fn sys_readlinkat(dirfd: i64, path: u64, buf: u64, size: u64) -> SysResult {
    if (size as i64) <= 0 { return Err(EINVAL); }
    let p = lookup_at(dirfd, path, AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH, false)?;
    let i = p.inode();
    if !i.is_lnk() { return Err(EINVAL); }
    let target = i.ops.readlink(&i)?;
    let n = target.len().min(size as usize);
    copy_to_user(buf, &target.as_bytes()[..n])?;
    Ok(n as u64)
}

// ---------------- attributes ----------------

fn sys_chmod(p: Result<Path>, mode: u64) -> SysResult {
    let p = p?;
    p.check_writable()?;
    let i = p.inode();
    let m = (i.mode() & super::S_IFMT) | (mode as u32 & 0o7777);
    let mut attr = SetAttr { mode: Some(m), ..Default::default() };
    namei::may_setattr(&i, &mut attr, false)?;
    namei::setattr(&i, &attr)?;
    i.touch_c();
    Ok(0)
}

fn sys_chown(p: Result<Path>, uid: u64, gid: u64) -> SysResult {
    use crate::cred::Which;
    let p = p?;
    let id = |w, v: u64| if v as u32 == u32::MAX { Ok(None) } else { crate::userns::arg(w, v as u32).map(Some) };
    let (uid, gid) = (id(Which::User, uid)?, id(Which::Group, gid)?);
    p.check_writable()?;
    let i = p.inode();
    let mut attr = SetAttr { uid, gid, ..Default::default() };
    namei::may_setattr(&i, &mut attr, false)?;
    namei::setattr(&i, &attr)?;
    i.touch_c();
    Ok(0)
}

/// Set the times. `now`: no explicit time (both "now" or left alone), which write access
/// to the file allows; explicit times need owning it (or CAP_FOWNER).
fn set_times(p: &Path, atime: Option<Timespec>, mtime: Option<Timespec>, now: bool) -> SysResult {
    if atime.is_none() && mtime.is_none() { return Ok(0); }
    p.check_writable()?;
    let i = &p.inode();
    let mut attr = SetAttr { atime, mtime, ..Default::default() };
    namei::may_setattr(i, &mut attr, now)?;
    namei::setattr(i, &attr)?;
    i.touch_c();
    Ok(0)
}

fn sys_utime(path: u64, times: u64) -> SysResult {
    let i = lookup_at(AT_FDCWD, path, 0, true)?;
    if times == 0 { let now = Timespec::now(); return set_times(&i, Some(now), Some(now), true); }
    let [a, m]: [i64; 2] = read_user(times)?;
    set_times(&i, Some(Timespec::from_secs(a)), Some(Timespec::from_secs(m)), false)
}

fn sys_utimes(dirfd: i64, path: u64, times: u64) -> SysResult {
    let i = lookup_at(dirfd, path, 0, true)?;
    if times == 0 { let now = Timespec::now(); return set_times(&i, Some(now), Some(now), true); }
    let [as_, au, ms, mu]: [i64; 4] = read_user(times)?;
    if !(0..1_000_000).contains(&au) || !(0..1_000_000).contains(&mu) { return Err(EINVAL); }
    set_times(&i, Some(Timespec { sec: as_, nsec: au as u32 * 1000 }), Some(Timespec { sec: ms, nsec: mu as u32 * 1000 }), false)
}

fn sys_utimensat(dirfd: i64, path: u64, times: u64, flags: u64) -> SysResult {
    const UTIME_NOW: i64 = (1 << 30) - 1;
    const UTIME_OMIT: i64 = (1 << 30) - 2;
    // path NULL: the file dirfd itself (futimens).
    let i = if path == 0 { get_file(dirfd as u64)?.path.clone() } else { lookup_at(dirfd, path, flags, true)? };
    let now = Timespec::now();
    if times == 0 { return set_times(&i, Some(now), Some(now), true); }
    let [as_, an, ms, mn]: [i64; 4] = read_user(times)?;
    let explicit = |n: i64| n != UTIME_NOW && n != UTIME_OMIT;
    let conv = |s: i64, n: i64| -> Result<Option<Timespec>> {
        match n {
            UTIME_NOW => Ok(Some(now)),
            UTIME_OMIT => Ok(None),
            0..=999_999_999 => Ok(Some(Timespec { sec: s, nsec: n as u32 })),
            _ => Err(EINVAL),
        }
    };
    set_times(&i, conv(as_, an)?, conv(ms, mn)?, !explicit(an) && !explicit(mn))
}

fn truncate_checked(i: &InodeRef, len: u64) -> Result<()> {
    if (len as i64) < 0 { return Err(EINVAL); }
    namei::truncate(i, len)?;
    let _g = i.lock.lock();
    super::kill_suid(i)
}

/// truncate(path): needs write permission (ftruncate goes by the descriptor's mode).
fn sys_truncate(p: &Path, len: u64) -> Result<()> {
    let i = &p.inode();
    if i.is_dir() { return Err(EISDIR); }
    if !i.is_reg() { return Err(EINVAL); }
    super::permission(i, super::MAY_WRITE)?;
    p.check_writable()?;
    truncate_checked(i, len)
}

fn sys_ftruncate(fd: u64, len: u64) -> SysResult {
    let f = get_file(fd)?;
    if !f.writable() { return Err(EINVAL); }
    truncate_checked(&f.inode, len).map(|_| 0)
}

fn sys_fallocate(fd: u64, mode: u64, off: u64, len: u64) -> SysResult {
    let f = get_file(fd)?;
    if mode != 0 { return Err(EOPNOTSUPP); }
    if !f.writable() { return Err(EBADF); }
    if !f.inode.is_reg() { return Err(ENODEV); }
    let end = off.checked_add(len).ok_or(EFBIG)?;
    // No preallocation: just make the file at least that long.
    if end > f.inode.size() { truncate_checked(&f.inode, end)?; }
    Ok(0)
}

fn sys_statfs(p: &Path, buf: u64) -> SysResult {
    let i = &p.inode();
    let mut st = i.sb.fs.statfs(&i.sb)?;
    // ST_RDONLY, ST_NOSUID, ST_NODEV, ST_NOEXEC are the MS_* bits.
    st.flags |= p.mnt.flags.load(core::sync::atomic::Ordering::Relaxed) & mount::MNT_FLAGS;
    if i.sb.read_only() { st.flags |= mount::MS_RDONLY; }
    put(buf, &st.to_bytes(i.sb.dev))
}

// ---------------- mount ----------------

fn opt_str(ptr: u64) -> Result<String> { if ptr == 0 { Ok(String::new()) } else { read_cstr(ptr, 4096) } }

fn sys_mount(source: u64, target: u64, fstype: u64, flags: u64, data: u64) -> SysResult {
    const MS_MGC_MSK: u64 = 0xffff_0000;
    const MS_MGC_VAL: u64 = 0xC0ED_0000;
    let flags = if flags & MS_MGC_MSK == MS_MGC_VAL { flags & !MS_MGC_MSK } else { flags };
    if !mount::may_mount() { return Err(EPERM); }
    let src = opt_str(source)?;
    let ty = opt_str(fstype)?;
    let data = opt_str(data)?;
    let t = lookup_at(AT_FDCWD, target, 0, true)?;
    mount::do_mount(&src, &t, &ty, flags, &data).map(|_| 0)
}

fn sys_swapon(path: u64, flags: u64) -> SysResult {
    if !crate::cred::capable(crate::cred::CAP_SYS_ADMIN) { return Err(EPERM); }
    let p = lookup_at(AT_FDCWD, path, 0, true)?;
    crate::mm::swap::swapon(&p, flags).map(|_| 0)
}

fn sys_swapoff(path: u64) -> SysResult {
    if !crate::cred::capable(crate::cred::CAP_SYS_ADMIN) { return Err(EPERM); }
    let p = lookup_at(AT_FDCWD, path, 0, true)?;
    crate::mm::swap::swapoff(&p).map(|_| 0)
}

fn sys_umount2(target: u64, flags: u64) -> SysResult {
    const UMOUNT_NOFOLLOW: u64 = 8;
    if flags & !(mount::MNT_FORCE | mount::MNT_DETACH | UMOUNT_NOFOLLOW) != 0 { return Err(EINVAL); }
    if !mount::may_mount() { return Err(EPERM); }
    let p = lookup_at(AT_FDCWD, target, if flags & UMOUNT_NOFOLLOW != 0 { AT_SYMLINK_NOFOLLOW } else { 0 }, true)?;
    mount::do_umount(p, flags & (mount::MNT_FORCE | mount::MNT_DETACH)).map(|_| 0)
}

fn sys_pivot_root(new: u64, put_old: u64) -> SysResult {
    if !mount::may_mount() { return Err(EPERM); }
    let (new, old) = (lookup_at(AT_FDCWD, new, 0, true)?, lookup_at(AT_FDCWD, put_old, 0, true)?);
    mount::pivot_root(&new, &old).map(|_| 0)
}

// ---------------- pipes ----------------

fn sys_pipe2(fds: u64, flags: u64) -> SysResult {
    if flags as u32 & !(O_CLOEXEC | O_NONBLOCK | super::O_DIRECT) != 0 { return Err(EINVAL); }
    check_user(fds, 8, true)?;
    let cloexec = flags as u32 & O_CLOEXEC != 0;
    let (r, w) = super::pipefs::new_pipe(flags as u32);
    let rfd = install_fd(r, cloexec, 0)?;
    let wfd = match install_fd(w, cloexec, 0) {
        Ok(fd) => fd,
        Err(e) => { sys_close(rfd)?; return Err(e); }
    };
    write_user(fds, [rfd as u32, wfd as u32])?;
    Ok(0)
}

fn sys_eventfd2(initval: u64, flags: u64) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK | super::eventfd::EFD_SEMAPHORE) != 0 { return Err(EINVAL); }
    install_fd(super::eventfd::new_eventfd(initval as u32, flags), flags & O_CLOEXEC != 0, 0)
}

const NS: u64 = 1_000_000_000;

/// A user `struct itimerspec` (interval, value) as ns.
fn read_itimerspec(ptr: u64) -> Result<(u64, u64)> {
    let [is, ins, vs, vns] = read_user::<[i64; 4]>(ptr)?;
    if is < 0 || vs < 0 || !(0..NS as i64).contains(&ins) || !(0..NS as i64).contains(&vns) { return Err(EINVAL); }
    Ok(((is as u64).saturating_mul(NS).saturating_add(ins as u64), (vs as u64).saturating_mul(NS).saturating_add(vns as u64)))
}

fn write_itimerspec(ptr: u64, (left, interval): (u64, u64)) -> Result<()> {
    write_user(ptr, [(interval / NS) as i64, (interval % NS) as i64, (left / NS) as i64, (left % NS) as i64])
}

fn sys_timerfd_create(clock: u64, flags: u64) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 { return Err(EINVAL); }
    install_fd(super::timerfd::new_timerfd(clock as u32, flags)?, flags & O_CLOEXEC != 0, 0)
}

fn sys_timerfd_settime(fd: u64, flags: u64, new: u64, old: u64) -> SysResult {
    use super::timerfd::{TFD_TIMER_ABSTIME, TFD_TIMER_CANCEL_ON_SET};
    if flags as u32 & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 { return Err(EINVAL); }
    let t = { let f = get_file(fd)?; super::timerfd::tfd(&f)? };
    let (interval, value) = read_itimerspec(new)?;
    if old != 0 { check_user(old, 32, true)?; }
    let prev = t.settime(flags as u32 & TFD_TIMER_ABSTIME != 0, value, interval);
    if old != 0 { write_itimerspec(old, prev)?; }
    Ok(0)
}

fn sys_timerfd_gettime(fd: u64, cur: u64) -> SysResult {
    let t = { let f = get_file(fd)?; super::timerfd::tfd(&f)? };
    write_itimerspec(cur, t.gettime())?;
    Ok(0)
}

/// signalfd4: a new signalfd (fd -1) or a new mask for an existing one.
fn sys_signalfd4(fd: u64, mask: u64, size: u64, flags: u64) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 || size != 8 { return Err(EINVAL); }
    let m: u64 = read_user(mask)?;
    if fd as i32 == -1 {
        return install_fd(super::signalfd::new_signalfd(m, flags), flags & O_CLOEXEC != 0, 0);
    }
    let s = { let f = get_file(fd)?; super::signalfd::sfd(&f)? };
    *s.mask.lock() = m & !crate::signal::UNBLOCKABLE;
    Ok(fd)
}

fn sys_inotify_init1(flags: u64) -> SysResult {
    let flags = flags as u32;
    if flags & !(O_CLOEXEC | O_NONBLOCK) != 0 { return Err(EINVAL); }
    install_fd(super::inotify::new_inotify(flags), flags & O_CLOEXEC != 0, 0)
}

fn sys_inotify_add_watch(fd: u64, path: u64) -> SysResult {
    let i = { let f = get_file(fd)?; super::inotify::ino(&f)? };
    lookup_at(AT_FDCWD, path, 0, true)?;
    Ok(i.add_watch() as u64)
}

fn sys_memfd_create(name: u64, flags: u64) -> SysResult {
    const MFD_CLOEXEC: u64 = 1; const MFD_ALLOW_SEALING: u64 = 2; const MFD_HUGETLB: u64 = 4;
    const MFD_NOEXEC_SEAL: u64 = 8; const MFD_EXEC: u64 = 0x10;
    // `unsigned int flags`: the register's upper half is whatever the caller left there.
    let flags = flags as u32 as u64;
    if flags & !(MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_HUGETLB | MFD_NOEXEC_SEAL | MFD_EXEC) != 0 { return Err(EINVAL); }
    if flags & MFD_HUGETLB != 0 { return Err(EINVAL); }
    // Linux: the name is at most 249 bytes (NAME_MAX minus "memfd:").
    let name = read_cstr(name, 250).map_err(|e| if e == ENAMETOOLONG { EINVAL } else { e })?;
    if name.len() > 249 { return Err(EINVAL); }
    install_fd(super::tmpfs::new_memfd(&name, flags & MFD_ALLOW_SEALING != 0), flags & MFD_CLOEXEC != 0, 0)
}

// ---------------- poll / select ----------------

const POLLIN: u16 = 1;
const POLLPRI: u16 = 2;
const POLLOUT: u16 = 4;
const POLLERR: u16 = 8;
const POLLHUP: u16 = 0x10;
const POLLNVAL: u16 = 0x20;

/// Readiness of `f` as poll revents for `events`.
fn revents(f: &File, events: u16) -> u16 {
    let (r, w, hup) = f.fops.poll(f);
    let mut rev = 0;
    if r && events & (POLLIN | POLLPRI) != 0 { rev |= POLLIN & events; }
    if w && events & POLLOUT != 0 { rev |= POLLOUT; }
    if hup { rev |= POLLHUP; }
    rev
}

/// Sleep until `ready` reports something, the timeout (ms) passes, or a signal
/// (EINTR; restarted only if no handler runs and there is no timeout).
fn poll_wait(files: &[FileRef], timeout_ms: Option<u64>, mut ready: impl FnMut() -> SysResult) -> SysResult {
    let mut statics: Vec<&'static crate::sync::WaitQueue> = Vec::new();
    let mut shared: Vec<Arc<crate::sync::WaitQueue>> = Vec::new();
    let mut net = false;
    for f in files {
        if f.fops.socket().is_some() { net = true; }
        for q in f.fops.poll_queues(f) {
            match q { PollWait::Static(s) => statics.push(s), PollWait::Shared(a) => shared.push(a) }
        }
    }
    let mut queues: Vec<&crate::sync::WaitQueue> = statics;
    queues.extend(shared.iter().map(|q| &**q));
    let deadline = timeout_ms.map(|ms| crate::time::monotonic_ns().saturating_add(ms.saturating_mul(1_000_000)));
    let intr = if timeout_ms.is_none() { ERESTARTNOHAND } else { EINTR };
    let mut result = Ok(0);
    process::wait_interruptible(&queues, deadline, intr, || {
        if net { crate::net::ns::poll(&crate::net::ns::current()); }
        result = ready();
        !matches!(result, Ok(0))
    })?;
    result
}

/// The signal mask argument of ppoll, pselect6 and epoll_pwait; None if there is none.
pub(crate) fn read_sigmask(p: u64, size: u64) -> core::result::Result<Option<u64>, i64> {
    if p == 0 { return Ok(None); }
    if size != 8 { return Err(EINVAL); }
    read_user::<u64>(p).map(Some)
}

/// `wait` with `mask` blocked instead, if there is one. When a signal interrupted it,
/// the mask stays for the way out of the system call, so that a signal only `mask` lets
/// through gets its handler (which returns to the old mask).
fn with_sigmask(mask: Option<u64>, wait: impl FnOnce() -> SysResult) -> SysResult {
    let Some(m) = mask else { return wait() };
    crate::signal::set_temporary_mask(m);
    let r = wait();
    if !matches!(r, Err(EINTR) | Err(ERESTARTNOHAND)) { crate::signal::restore_temporary_mask(); }
    r
}

fn sys_poll(fds: u64, nfds: u64, timeout_ms: Option<u64>) -> SysResult {
    if nfds > MAX_FDS as u64 { return Err(EINVAL); }
    check_user(fds, nfds * 8, true)?;
    let mut entries: Vec<(Option<FileRef>, u16)> = Vec::new();
    for i in 0..nfds {
        let [fd, ev]: [u32; 2] = read_user(fds + i * 8)?;
        let f = if (fd as i32) < 0 { None } else { Some(get_file(fd as u64).ok()) }.flatten();
        let ev = if (fd as i32) < 0 { 0 } else { ev as u16 };
        entries.push((f, if (fd as i32) >= 0 && get_file(fd as u64).is_err() { 0xffff } else { ev }));
    }
    let files: Vec<FileRef> = entries.iter().filter_map(|e| e.0.clone()).collect();
    poll_wait(&files, timeout_ms, || {
        let mut n = 0;
        for (i, (f, ev)) in entries.iter().enumerate() {
            let rev = match f { Some(f) => revents(f, *ev), None if *ev == 0xffff => POLLNVAL, None => 0 };
            write_user(fds + i as u64 * 8 + 6, rev)?;
            if rev != 0 { n += 1; }
        }
        Ok(n)
    })
}

fn sys_select(nfds: u64, rset: u64, wset: u64, eset: u64, timeout_ms: Option<u64>) -> SysResult {
    if nfds > MAX_FDS as u64 { return Err(EINVAL); }
    let words = nfds.div_ceil(64);
    let read_set = |p: u64| -> Result<Vec<u64>> {
        if p == 0 { return Ok(alloc::vec![0; words as usize]); }
        (0..words).map(|i| read_user::<u64>(p + i * 8)).collect()
    };
    let (want_r, want_w) = (read_set(rset)?, read_set(wset)?);
    let mut files: Vec<(u64, FileRef, bool, bool)> = Vec::new();
    for fd in 0..nfds {
        let (w, b) = ((fd / 64) as usize, 1u64 << (fd % 64));
        let (r_want, w_want) = (want_r[w] & b != 0, want_w[w] & b != 0);
        if !r_want && !w_want { continue; }
        files.push((fd, get_file(fd)?, r_want, w_want));
    }
    let (mut out_r, mut out_w) = (alloc::vec![0u64; words as usize], alloc::vec![0u64; words as usize]);
    let list: Vec<FileRef> = files.iter().map(|f| f.1.clone()).collect();
    let n = poll_wait(&list, timeout_ms, || {
        let mut n = 0;
        out_r.iter_mut().for_each(|x| *x = 0);
        out_w.iter_mut().for_each(|x| *x = 0);
        for (fd, f, r_want, w_want) in &files {
            let (w, b) = ((fd / 64) as usize, 1u64 << (fd % 64));
            let rev = revents(f, POLLIN | POLLOUT);
            if *r_want && rev & (POLLIN | POLLHUP | POLLERR) != 0 { out_r[w] |= b; n += 1; }
            if *w_want && rev & (POLLOUT | POLLERR) != 0 { out_w[w] |= b; n += 1; }
        }
        Ok(n)
    })?;
    for i in 0..words {
        if rset != 0 { write_user(rset + i * 8, out_r[i as usize])?; }
        if wset != 0 { write_user(wset + i * 8, out_w[i as usize])?; }
        if eset != 0 { write_user(eset + i * 8, 0u64)?; }
    }
    Ok(n)
}

// ---------------- exec ----------------

/// Open `path` (relative to the cwd) for exec: (the file, where it is). exec maps the
/// program from the file's page cache (mm/exec.rs).
pub fn open_executable(path: &str) -> Result<(FileRef, Path)> {
    let p = namei::lookup_path(&root(), &super::current_cwd(), path, FOLLOW)?;
    let i = p.inode();
    if i.is_dir() || !i.is_reg() { return Err(EACCES); }
    super::permission(&i, super::MAY_EXEC)?;
    if p.mnt.flags.load(core::sync::atomic::Ordering::Relaxed) & mount::MS_NOEXEC != 0 { return Err(EACCES); }
    if i.mapping.is_none() { return Err(EACCES); }
    let f = namei::open_path(p.clone(), O_RDONLY)?;
    Ok((f, p))
}

/// The console, opened read-write (stdin/stdout/stderr of processes the kernel starts).
pub fn open_console() -> Result<FileRef> {
    let r = mount::root_path();
    namei::open(&r, &r, "/dev/console", super::O_RDWR, 0)
}
