//! Path resolution, and the namespace operations built on it (open, mkdir, link,
//! unlink, rename, ...).
//!
//! Rules (Linux's):
//! - Absolute paths start at the process root, relative ones at the start directory
//!   (cwd or a dirfd). "/.." is "/".
//! - `..` at the root of a mount goes to the parent mount's mount point first (so it
//!   crosses mounts upwards); after every step down, mounts on the dentry reached are
//!   followed (crossing downwards).
//! - Symlinks in the middle of a path are always followed; the final component only
//!   with `FOLLOW` (or a trailing slash). At most `MAXSYMLINKS` (40) per resolution,
//!   then ELOOP. Magic links (/proc/<pid>/fd/N) jump straight to their target.
//! - A trailing slash requires a directory (ENOTDIR otherwise).
//!
//! Permissions (Linux's): searching a directory needs x on it; creating or removing a
//! name needs w and x on its directory, and in a sticky (+t) directory removing or
//! replacing a name also needs owning the file or the directory (or CAP_FOWNER);
//! moving a directory to another parent needs w on it (its ".." changes). New files
//! belong to the filesystem uid, and to the directory's group if it is set-group-ID
//! (new directories inherit that bit), else to the filesystem gid.
//!
//! Directory changes lock the parent directory's inode (`Inode::lock`), look the name
//! up under that lock, call the filesystem, then update the dentry cache. Renames
//! between directories also take the superblock's `rename_lock` first and lock the two
//! directories in address order.
use super::dentry::{self, d_alloc, d_lookup, DentryRef};
use super::file::FileRef;
use super::inode::Link;
use super::mount::{self, lookup_mnt, Path};
use super::{in_group_or_fsetid, owner_or_capable, permission, InodeRef, Result, SetAttr, MAY_EXEC, MAY_READ, MAY_WRITE};
use super::{S_ISGID, S_ISUID, S_ISVTX, S_IXGRP};
use super::{O_ACCMODE, O_CREAT, O_DIRECTORY, O_EXCL, O_NOFOLLOW, O_PATH, O_RDONLY, O_TRUNC};
use super::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFMT, S_IFREG, S_IFSOCK};
use crate::syscall::errno::*;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// Follow a symlink in the last component.
pub const FOLLOW: u32 = 1;
/// The result must be a directory.
pub const DIRECTORY: u32 = 2;
/// An empty path names the start directory itself (AT_EMPTY_PATH).
pub const EMPTY: u32 = 4;

pub const MAXSYMLINKS: u32 = 40;
pub const NAME_MAX: usize = 255;
pub const PATH_MAX: usize = 4096;

pub const RENAME_NOREPLACE: u32 = 1;
pub const RENAME_EXCHANGE: u32 = 2;
pub const RENAME_WHITEOUT: u32 = 4;

struct Walker { root: Path, links: u32 }

/// Go up from `p` (`..`), crossing mount points; never above `root`.
fn dotdot(p: &Path, root: &Path) -> Path {
    let mut cur = p.clone();
    loop {
        if cur.same(root) { return cur; }
        if cur.is_mount_root() {
            match cur.mnt.attached_at() { Some(at) => { cur = at; continue; } None => return cur }
        }
        break;
    }
    let parent = cur.dentry.parent().unwrap_or_else(|| cur.dentry.clone());
    follow_mounts(Path { mnt: cur.mnt, dentry: parent })
}

/// Step onto whatever is mounted on `p` (repeatedly: mounts can stack).
pub fn follow_mounts(mut p: Path) -> Path {
    while let Some(m) = lookup_mnt(&p.mnt, &p.dentry) {
        p = Path { dentry: m.root.clone(), mnt: m };
    }
    p
}

/// The dentry cache's entry for `name`, if there is one and the filesystem stands by it. A
/// mount point stays whatever became of the directory under it.
fn cached(dir: &Path, inode: &InodeRef, name: &str) -> Result<Option<DentryRef>> {
    let Some(d) = d_lookup(&dir.dentry, name) else { return Ok(None) };
    let ok = d.is_mountpoint() || inode.ops.revalidate(inode, name, d.inode().as_ref())?;
    Ok(ok.then_some(d))
}

/// The dentry of `name` in `dir`, not following mounts. The directory is locked.
fn child_locked(dir: &Path, inode: &InodeRef, name: &str) -> Result<DentryRef> {
    if let Some(d) = cached(dir, inode, name)? { return Ok(d); }
    // (Out of date, if there is one.)
    if let Some(d) = d_lookup(&dir.dentry, name) { dentry::d_delete(&d); }
    let found = inode.ops.lookup(inode, name)?;
    Ok(d_alloc(&dir.dentry, name, found, inode.ops.cacheable()))
}

/// The child `name` of directory `dir` (may be negative). `locked`: the caller holds
/// the directory's inode lock already.
pub fn lookup_child(dir: &Path, name: &str, locked: bool) -> Result<Path> {
    if name.len() > NAME_MAX { return Err(ENAMETOOLONG); }
    let inode = dir.inode();
    if !inode.is_dir() { return Err(ENOTDIR); }
    permission(&inode, MAY_EXEC)?;
    let d = match cached(dir, &inode, name)? {
        Some(d) => d,
        None => {
            let _g = if locked { None } else { Some(inode.lock.lock()) };
            child_locked(dir, &inode, name)?
        }
    };
    Ok(follow_mounts(Path { mnt: dir.mnt.clone(), dentry: d }))
}

fn split(path: &str) -> (Vec<&str>, bool) {
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    let trailing = path.ends_with('/') && !comps.is_empty();
    (comps, trailing)
}

impl Walker {
    fn new(root: &Path) -> Walker { Walker { root: root.clone(), links: 0 } }

    /// Resolve `path` from `start`; the last component's symlink is followed if
    /// `follow_last`. The result is positive.
    fn walk(&mut self, start: &Path, path: &str, follow_last: bool) -> Result<Path> {
        if path.len() >= PATH_MAX { return Err(ENAMETOOLONG); }
        if path.is_empty() { return Err(ENOENT); }
        let mut cur = if path.starts_with('/') { self.root.clone() } else { start.clone() };
        let (comps, trailing) = split(path);
        for (i, comp) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            cur = self.step(&cur, comp, !last || follow_last || trailing)?;
        }
        if trailing && !cur.inode().is_dir() { return Err(ENOTDIR); }
        Ok(cur)
    }

    /// One component from directory `cur`.
    fn step(&mut self, cur: &Path, comp: &str, follow: bool) -> Result<Path> {
        if !cur.inode().is_dir() { return Err(ENOTDIR); }
        let next = match comp {
            "." => { permission(&cur.inode(), MAY_EXEC)?; cur.clone() }
            ".." => { permission(&cur.inode(), MAY_EXEC)?; dotdot(cur, &self.root) }
            name => lookup_child(cur, name, false)?,
        };
        let inode = next.dentry.inode().ok_or(ENOENT)?;
        if follow && inode.is_lnk() { return self.follow_link(cur, &next, &inode); }
        Ok(next)
    }

    fn follow_link(&mut self, dir: &Path, link: &Path, inode: &InodeRef) -> Result<Path> {
        self.links += 1;
        if self.links > MAXSYMLINKS { return Err(ELOOP); }
        let _ = link;
        match inode.ops.get_link(inode)? {
            Link::Jump(p) => Ok(p),
            Link::Path(target) => {
                if target.is_empty() { return Err(ENOENT); }
                self.walk(dir, &target, true)
            }
        }
    }

    /// Resolve all but the last component: (directory, last name, trailing slash).
    /// "/" (no components) gives an empty name.
    fn parent(&mut self, start: &Path, path: &str) -> Result<(Path, String, bool)> {
        if path.len() >= PATH_MAX { return Err(ENAMETOOLONG); }
        if path.is_empty() { return Err(ENOENT); }
        let mut cur = if path.starts_with('/') { self.root.clone() } else { start.clone() };
        let (comps, trailing) = split(path);
        let Some((last, dirs)) = comps.split_last() else { return Ok((cur, String::new(), true)) };
        for c in dirs { cur = self.step(&cur, c, true)?; }
        if !cur.inode().is_dir() { return Err(ENOTDIR); }
        Ok((cur, String::from(*last), trailing))
    }
}

/// Resolve `path` (relative paths from `start`) to an existing file.
pub fn lookup_path(root: &Path, start: &Path, path: &str, flags: u32) -> Result<Path> {
    if path.is_empty() && flags & EMPTY != 0 { return Ok(start.clone()); }
    let p = Walker::new(root).walk(start, path, flags & FOLLOW != 0)?;
    if flags & DIRECTORY != 0 && !p.inode().is_dir() { return Err(ENOTDIR); }
    Ok(p)
}

/// Resolve the directory part of `path`: (directory, last component, trailing slash).
pub fn lookup_parent(root: &Path, start: &Path, path: &str) -> Result<(Path, String, bool)> {
    Walker::new(root).parent(start, path)
}

/// Follow the symlink at `link` (in directory `dir`) to its target, counting it.
pub fn resolve_link(root: &Path, dir: &Path, link: &Path) -> Result<Path> {
    let inode = link.inode();
    Walker::new(root).follow_link(dir, link, &inode)
}

// ---------------- open ----------------

/// The umask of the current process.
fn umask() -> u32 { crate::process::with_current(|p| p.umask) }

/// open(): resolve (creating with O_CREAT), check, truncate with O_TRUNC, and make the
/// open file description.
pub fn open(root: &Path, start: &Path, path: &str, flags: u32, mode: u32) -> Result<FileRef> {
    let follow = flags & O_NOFOLLOW == 0;
    let mut created = false;
    let target = if flags & O_CREAT != 0 {
        let (dir, last, trailing) = lookup_parent(root, start, path)?;
        if last.is_empty() || last == "." || last == ".." { return Err(EISDIR); }
        let dinode = dir.inode();
        let child = {
            let _g = dinode.lock.lock();
            let child = lookup_child(&dir, &last, true)?;
            match child.dentry.inode() {
                None => {
                    if trailing { return Err(EISDIR); }
                    dir.check_writable()?;
                    permission(&dinode, MAY_WRITE | MAY_EXEC)?;
                    let i = dinode.ops.create(&dinode, &last, mode & !umask() & 0o7777)?;
                    let owned = init_owner(&dinode, &i);
                    child.dentry.instantiate(i);
                    owned?;
                    created = true;
                    child
                }
                Some(_) if flags & O_EXCL != 0 => return Err(EEXIST),
                Some(_) => child,
            }
        };
        let inode = child.inode();
        if !created && inode.is_lnk() {
            if !follow { return Err(ELOOP); }
            resolve_link(root, &dir, &child)?
        } else {
            child
        }
    } else {
        let p = lookup_path(root, start, path, if follow { FOLLOW } else { 0 })?;
        if !follow && p.inode().is_lnk() && flags & O_PATH == 0 { return Err(ELOOP); }
        p
    };
    let inode = target.inode();
    if flags & O_DIRECTORY != 0 && !inode.is_dir() { return Err(ENOTDIR); }
    let acc = flags & O_ACCMODE;
    if flags & O_PATH == 0 {
        if inode.is_dir() && (acc != O_RDONLY || flags & O_CREAT != 0 && !created) {
            return Err(EISDIR);
        }
        let mask = match acc { O_RDONLY => MAY_READ, 1 => MAY_WRITE, _ => MAY_READ | MAY_WRITE };
        // The creator may open what it just made whatever its mode (open("f", O_CREAT|O_RDWR, 0)).
        if !created { permission(&inode, mask)?; }
        if flags & super::O_NOATIME != 0 && !owner_or_capable(&inode) { return Err(EPERM); }
        if acc != O_RDONLY && (inode.is_reg() || inode.is_dir()) { target.check_writable()?; }
        if flags & O_TRUNC != 0 && acc != O_RDONLY && inode.is_reg() && !created {
            truncate(&inode, 0)?;
            let _g = inode.lock.lock();
            super::kill_suid(&inode)?;
        }
    }
    open_path(target, flags)
}

/// Make an open file for an already resolved path.
pub fn open_path(p: Path, flags: u32) -> Result<FileRef> {
    let inode = p.inode();
    let stored = flags & !(O_CREAT | O_EXCL | super::O_NOCTTY | O_TRUNC | super::O_CLOEXEC);
    let fops: Arc<dyn super::FileOps> = if flags & O_PATH != 0 {
        Arc::new(PathOnly)
    } else {
        match inode.mode() & S_IFMT {
            S_IFCHR | S_IFBLK if p.mnt.has(mount::MS_NODEV) => return Err(EACCES),
            S_IFCHR => super::chrdev::open_fops(inode.meta.lock().rdev)?,
            S_IFBLK => super::bdev::open_fops(inode.meta.lock().rdev)?,
            S_IFIFO => super::pipefs::fifo_fops(),
            S_IFSOCK => return Err(ENXIO),
            super::S_IFLNK => return Err(ELOOP),
            _ => inode.ops.file_ops(&inode),
        }
    };
    let noctty = flags & (O_PATH | super::O_NOCTTY) != 0 || flags & O_ACCMODE == super::O_WRONLY || inode.mode() & S_IFMT != S_IFCHR;
    let f = super::File::new(p, stored, fops);
    f.fops.open(&f)?;
    if !noctty { crate::pty::opened(inode.meta.lock().rdev); }
    Ok(f)
}

/// An O_PATH file: a handle on a location, no I/O.
struct PathOnly;
impl super::FileOps for PathOnly {
    fn read(&self, _f: &super::File, _b: &mut [u8], _p: &mut u64) -> Result<usize> { Err(EBADF) }
    fn write(&self, _f: &super::File, _b: &[u8], _p: &mut u64) -> Result<usize> { Err(EBADF) }
}

/// Change a file's size (truncate/ftruncate/O_TRUNC).
pub fn truncate(inode: &InodeRef, size: u64) -> Result<()> {
    if inode.is_dir() { return Err(EISDIR); }
    if !inode.is_reg() { return Err(EINVAL); }
    if size > super::file::MAX_FILE_SIZE { return Err(EFBIG); }
    inode.sb.check_writable()?;
    if inode.swapfile.load(core::sync::atomic::Ordering::Acquire) { return Err(ETXTBSY); }
    let _g = inode.lock.lock();
    inode.ops.setattr(inode, &SetAttr { size: Some(size), ..Default::default() })
}

/// Check a chmod/chown/utimes change by the current process (Linux's setattr_prepare),
/// adjusting it: changing the owner needs CAP_CHOWN; the owner may change the group to
/// one it is in; changing the mode or setting explicit times needs owning the file or
/// CAP_FOWNER (setting both times to now also allowed with write access, `now`). chmod
/// by someone not in the file's group and without CAP_FSETID drops set-group-ID; chown
/// of a non-directory drops set-user-ID, and set-group-ID if group-executable.
pub fn may_setattr(inode: &InodeRef, attr: &mut SetAttr, now: bool) -> Result<()> {
    use crate::cred::{with_file_cred, CAP_CHOWN};
    let (mode, uid, gid) = { let m = inode.meta.lock(); (m.mode, m.uid, m.gid) };
    let chown = attr.uid.is_some() || attr.gid.is_some();
    let (nuid, ngid) = (attr.uid.unwrap_or(uid), attr.gid.unwrap_or(gid));
    if chown {
        let ok = with_file_cred(uid, gid, |c, caps| {
            caps & 1 << CAP_CHOWN != 0 || (nuid == uid && c.fsuid == uid && (ngid == gid || c.in_group(ngid)))
        });
        if !ok { return Err(EPERM); }
    }
    if let Some(m) = attr.mode.as_mut() {
        if !owner_or_capable(inode) { return Err(EPERM); }
        if *m & S_ISGID != 0 && !in_group_or_fsetid(uid, ngid) { *m &= !S_ISGID; }
    }
    if attr.atime.is_some() || attr.mtime.is_some() {
        if !owner_or_capable(inode) {
            if !now { return Err(EPERM); }
            permission(inode, MAY_WRITE)?;
        }
    }
    if chown && !super::is_dir(mode) {
        let base = attr.mode.unwrap_or(mode);
        let mut kill = base & S_ISUID;
        if base & (S_ISGID | S_IXGRP) == S_ISGID | S_IXGRP { kill |= S_ISGID; }
        if kill != 0 { attr.mode = Some(base & !kill); }
    }
    Ok(())
}

/// Give the new file `i` in directory `dir` its owner and group (see the module notes),
/// before it gets its name (which it gets even if this fails: the file exists). Set-group-ID on a new group-executable file is dropped if
/// the creator is not in its group (and lacks CAP_FSETID).
fn init_owner(dir: &InodeRef, i: &InodeRef) -> Result<()> {
    let (dmode, dgid) = { let m = dir.meta.lock(); (m.mode, m.gid) };
    let (fsuid, fsgid) = crate::cred::with_current_cred(|c, _| (c.fsuid, c.fsgid));
    let (mode, uid, gid) = { let m = i.meta.lock(); (m.mode, m.uid, m.gid) };
    let ngid = if dmode & S_ISGID != 0 { dgid } else { fsgid };
    let mut nmode = mode;
    if super::is_dir(mode) {
        if dmode & S_ISGID != 0 { nmode |= S_ISGID; }
    } else if mode & (S_ISGID | S_IXGRP) == S_ISGID | S_IXGRP && !in_group_or_fsetid(fsuid, ngid) {
        nmode &= !S_ISGID;
    }
    if (nmode, fsuid, ngid) == (mode, uid, gid) { return Ok(()); }
    match i.ops.setattr(i, &SetAttr { mode: (nmode != mode).then_some(nmode), uid: Some(fsuid), gid: Some(ngid), ..Default::default() }) {
        Err(EPERM) if i.ops.foreign_owner() => Ok(()),
        r => r,
    }
}

/// May the current process remove (or replace) `victim`'s name in `dir`? w and x on
/// the directory; in a sticky directory, also owning the file or the directory.
fn may_delete(dir: &InodeRef, victim: &InodeRef) -> Result<()> {
    permission(dir, MAY_WRITE | MAY_EXEC)?;
    let (dmode, duid) = { let m = dir.meta.lock(); (m.mode, m.uid) };
    if dmode & S_ISVTX != 0 {
        let (vuid, vgid) = { let m = victim.meta.lock(); (m.uid, m.gid) };
        let ok = crate::cred::with_file_cred(vuid, vgid, |c, caps| {
            c.fsuid == vuid || c.fsuid == duid || caps & 1 << crate::cred::CAP_FOWNER != 0
        });
        if !ok { return Err(EPERM); }
    }
    Ok(())
}

/// chmod/chown/utimes (checked by `may_setattr`).
pub fn setattr(inode: &InodeRef, attr: &SetAttr) -> Result<()> {
    inode.sb.check_writable()?;
    let _g = inode.lock.lock();
    inode.ops.setattr(inode, attr)
}

// ---------------- creating names ----------------

/// Look up the parent of `path` and run `f(dir, dir inode, name, child)` with the
/// directory locked, `child` being the (possibly negative) entry. Rejects "/" and
/// "."/".." with `dot_err`.
fn with_parent<R>(root: &Path, start: &Path, path: &str, dot_err: i64,
                  f: impl FnOnce(&Path, &InodeRef, &str, &Path, bool) -> Result<R>) -> Result<R> {
    let (dir, last, trailing) = lookup_parent(root, start, path)?;
    if last.is_empty() || last == "." || last == ".." { return Err(dot_err); }
    let dinode = dir.inode();
    let _g = dinode.lock.lock();
    let child = lookup_child(&dir, &last, true)?;
    f(&dir, &dinode, &last, &child, trailing)
}

pub fn mkdir(root: &Path, start: &Path, path: &str, mode: u32) -> Result<()> {
    let r = with_parent(root, start, path, EEXIST, |dir, dinode, name, child, _| {
        if child.dentry.inode().is_some() { return Err(EEXIST); }
        dir.check_writable()?;
        permission(dinode, MAY_WRITE | MAY_EXEC)?;
        let i = dinode.ops.mkdir(dinode, name, mode & !umask() & 0o7777)?;
        let owned = init_owner(dinode, &i);
        child.dentry.instantiate(i);
        owned?;
        Ok(())
    });
    r
}

pub fn mknod(root: &Path, start: &Path, path: &str, mode: u32, dev: u64) -> Result<()> {
    let ty = if mode & S_IFMT == 0 { S_IFREG } else { mode & S_IFMT };
    if !matches!(ty, S_IFREG | S_IFCHR | S_IFBLK | S_IFIFO | S_IFSOCK) { return Err(if ty == S_IFDIR { EPERM } else { EINVAL }); }
    if matches!(ty, S_IFCHR | S_IFBLK) && !crate::cred::capable(crate::cred::CAP_MKNOD) { return Err(EPERM); }
    with_parent(root, start, path, EEXIST, |dir, dinode, name, child, trailing| {
        if child.dentry.inode().is_some() { return Err(EEXIST); }
        if trailing { return Err(ENOENT); }
        dir.check_writable()?;
        permission(dinode, MAY_WRITE | MAY_EXEC)?;
        let perm = mode & !umask() & 0o7777;
        let i = if ty == S_IFREG { dinode.ops.create(dinode, name, perm)? } else { dinode.ops.mknod(dinode, name, ty | perm, dev)? };
        let owned = init_owner(dinode, &i);
        child.dentry.instantiate(i);
        owned?;
        Ok(())
    })
}

pub fn symlink(root: &Path, start: &Path, target: &str, path: &str) -> Result<()> {
    if target.is_empty() { return Err(ENOENT); }
    if target.len() >= PATH_MAX { return Err(ENAMETOOLONG); }
    with_parent(root, start, path, EEXIST, |dir, dinode, name, child, trailing| {
        if child.dentry.inode().is_some() { return Err(EEXIST); }
        if trailing { return Err(ENOENT); }
        dir.check_writable()?;
        permission(dinode, MAY_WRITE | MAY_EXEC)?;
        let i = dinode.ops.symlink(dinode, name, target)?;
        let owned = init_owner(dinode, &i);
        child.dentry.instantiate(i);
        owned?;
        Ok(())
    })
}

/// A new name `newpath` for the existing `old`.
pub fn link(root: &Path, old: &Path, nstart: &Path, newpath: &str) -> Result<()> {
    let target = old.inode();
    if target.is_dir() { return Err(EPERM); }
    with_parent(root, nstart, newpath, EEXIST, |dir, dinode, name, child, trailing| {
        if !Arc::ptr_eq(&dir.mnt, &old.mnt) { return Err(EXDEV); }
        if child.dentry.inode().is_some() { return Err(EEXIST); }
        if trailing { return Err(ENOENT); }
        if target.nlink() == 0 { return Err(ENOENT); } // unlinked already
        dir.check_writable()?;
        permission(dinode, MAY_WRITE | MAY_EXEC)?;
        dinode.ops.link(dinode, name, &target)?;
        child.dentry.instantiate(target.clone());
        Ok(())
    })
}

// ---------------- removing names ----------------

pub fn unlink(root: &Path, start: &Path, path: &str) -> Result<()> {
    let victim = with_parent(root, start, path, EISDIR, |dir, dinode, name, child, trailing| {
        let v = child.dentry.inode().ok_or(ENOENT)?;
        if v.is_dir() { return Err(EISDIR); }
        if trailing { return Err(ENOTDIR); }
        // (`child` is on another mount if a file is mounted on the name.)
        if !Arc::ptr_eq(&child.mnt, &dir.mnt) || mount::busy(&child.dentry) { return Err(EBUSY); }
        dir.check_writable()?;
        may_delete(dinode, &v)?;
        dinode.ops.unlink(dinode, name, &v)?;
        dentry::d_delete(&child.dentry);
        Ok((v, child.dentry.clone()))
    })?;
    mount::detach_from(&victim.1);
    drop(victim); // possibly the last reference: frees the file (outside the dir lock)
    Ok(())
}

pub fn rmdir(root: &Path, start: &Path, path: &str) -> Result<()> {
    let (dir, last, _) = lookup_parent(root, start, path)?;
    match last.as_str() {
        "" => return Err(EBUSY),
        "." => return Err(EINVAL),
        ".." => return Err(ENOTEMPTY),
        _ => {}
    }
    let dinode = dir.inode();
    let victim = {
        let _g = dinode.lock.lock();
        permission(&dinode, MAY_EXEC)?;
        // Not following mounts here: a mount point is busy.
        let d = child_locked(&dir, &dinode, &last)?;
        let v = d.inode().ok_or(ENOENT)?;
        if !v.is_dir() { return Err(ENOTDIR); }
        if mount::busy(&d) { return Err(EBUSY); }
        dir.check_writable()?;
        may_delete(&dinode, &v)?;
        let _vg = v.lock.lock();
        dinode.ops.rmdir(&dinode, &last, &v)?;
        dentry::d_delete(&d);
        drop(_vg);
        (v, d)
    };
    mount::detach_from(&victim.1);
    drop(victim);
    Ok(())
}

// ---------------- rename ----------------

pub(super) fn is_ancestor(anc: &DentryRef, d: &DentryRef) -> bool {
    let mut cur = Some(d.clone());
    while let Some(c) = cur {
        if Arc::ptr_eq(&c, anc) { return true; }
        cur = c.parent();
    }
    false
}

pub fn rename(root: &Path, ostart: &Path, old: &str, nstart: &Path, new: &str, flags: u32) -> Result<()> {
    if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0 { return Err(EINVAL); }
    if flags & RENAME_NOREPLACE != 0 && flags & RENAME_EXCHANGE != 0 { return Err(EINVAL); }
    let (odir, oname, otrail) = lookup_parent(root, ostart, old)?;
    let (ndir, nname, ntrail) = lookup_parent(root, nstart, new)?;
    for n in [&oname, &nname] {
        if n.is_empty() || n == "." || n == ".." { return Err(EBUSY); }
    }
    if !Arc::ptr_eq(&odir.mnt, &ndir.mnt) { return Err(EXDEV); }
    let (oi, ni) = (odir.inode(), ndir.inode());
    odir.check_writable()?;
    let same_dir = Arc::ptr_eq(&oi, &ni);
    let _rl = if same_dir { None } else { Some(oi.sb.rename_lock.lock()) };
    // If one directory is inside the other, the outer one first, as unlink and rmdir lock
    // a parent before its child. Otherwise any order does: only renames lock two unrelated
    // directories, one at a time under `rename_lock` (which also keeps the tree still).
    let (_g1, _g2) = if same_dir {
        (oi.lock.lock(), None)
    } else if !is_ancestor(&ndir.dentry, &odir.dentry) {
        let a = oi.lock.lock(); (a, Some(ni.lock.lock()))
    } else {
        let b = ni.lock.lock(); (b, Some(oi.lock.lock()))
    };
    let od = child_locked(&odir, &oi, &oname)?;
    permission(&oi, MAY_EXEC)?;
    permission(&ni, MAY_EXEC)?;
    let src = od.inode().ok_or(ENOENT)?;
    let nd = child_locked(&ndir, &ni, &nname)?;
    let dst = nd.inode();
    if (otrail || ntrail) && !src.is_dir() { return Err(ENOTDIR); }
    if mount::busy(&od) || mount::busy(&nd) { return Err(EBUSY); }
    // Permissions (Linux's vfs_rename): the source name goes, the target name is made or
    // replaced, and a directory moving to another parent gets a new "..".
    may_delete(&oi, &src)?;
    match &dst { Some(d) => may_delete(&ni, d)?, None => permission(&ni, MAY_WRITE | MAY_EXEC)? }
    if !same_dir {
        if src.is_dir() { permission(&src, MAY_WRITE)?; }
        if flags & RENAME_EXCHANGE != 0 { if let Some(d) = dst.as_ref().filter(|d| d.is_dir()) { permission(d, MAY_WRITE)?; } }
    }
    if flags & RENAME_EXCHANGE != 0 {
        let dst = dst.ok_or(ENOENT)?;
        if src.is_dir() && is_ancestor(&od, &ndir.dentry) { return Err(EINVAL); }
        if dst.is_dir() && is_ancestor(&nd, &odir.dentry) { return Err(EINVAL); }
        if Arc::ptr_eq(&src, &dst) { return Ok(()); }
        oi.ops.rename(&oi, &oname, &ni, &nname, flags)?;
        dentry::d_exchange(&od, &nd);
        return Ok(());
    }
    let into_itself = src.is_dir() && is_ancestor(&od, &ndir.dentry);
    if let Some(dst) = &dst {
        if flags & RENAME_NOREPLACE != 0 { return Err(EEXIST); }
        // The target holds the source, so it isn't empty (and may be `odir`, locked above).
        if dst.is_dir() && is_ancestor(&nd, &odir.dentry) { return Err(ENOTEMPTY); }
        if into_itself { return Err(EINVAL); }
        if Arc::ptr_eq(&src, dst) {
            // One name, spelt in another case (FAT): the case changes. Otherwise two
            // names of one file: nothing to do.
            if Arc::ptr_eq(&od, &nd) && oname != nname && oi.sb.casefold.load(core::sync::atomic::Ordering::Relaxed) {
                oi.ops.rename(&oi, &oname, &ni, &nname, flags)?;
                dentry::d_move(&od, &ndir.dentry, &nname);
            }
            return Ok(());
        }
        match (src.is_dir(), dst.is_dir()) {
            (true, false) => return Err(ENOTDIR),
            (false, true) => return Err(EISDIR),
            _ => {}
        }
    }
    if into_itself { return Err(EINVAL); }
    let _vg = dst.as_ref().filter(|d| d.is_dir()).map(|d| d.lock.lock());
    oi.ops.rename(&oi, &oname, &ni, &nname, flags)?;
    dentry::d_delete(&nd);
    drop(_vg);
    dentry::d_move(&od, &ndir.dentry, &nname);
    drop(_g2);
    drop(_g1);
    drop(_rl);
    mount::detach_from(&nd);
    drop(dst); // a replaced file may be freed now, outside the locks
    Ok(())
}

// ---------------- names of paths ----------------

/// getcwd(): the current directory's path from the process root (ENOENT if it was
/// removed).
pub fn getcwd() -> Result<String> {
    let (root, cwd) = (super::current_root(), super::current_cwd());
    if !cwd.dentry.is_hashed() && !cwd.dentry.is_root() { return Err(ENOENT); }
    Ok(super::mount::d_path(&cwd, &root))
}
