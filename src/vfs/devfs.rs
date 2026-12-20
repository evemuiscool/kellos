//! devfs: /dev is a tmpfs instance filled with device nodes at boot. The nodes open
//! through the character-device registry (chrdev.rs) and the block devices (bdev.rs),
//! like nodes made with mknod anywhere else.
use super::chrdev::{MEM_MAJOR, TTYAUX_MAJOR, TTY_MAJOR};
use super::mount::{self, Path};
use super::{makedev, namei, tmpfs, InodeRef, Result, S_IFBLK, S_IFCHR};
use crate::sync::SpinLockNoIrq;
use alloc::string::String;
use alloc::vec::Vec;

static ROOT: SpinLockNoIrq<Option<InodeRef>> = SpinLockNoIrq::new(None);
static BLOCK_NODES: SpinLockNoIrq<Vec<String>> = SpinLockNoIrq::new(Vec::new());
/// Character nodes drivers asked for before /dev existed: (name, mode, rdev).
static PENDING: SpinLockNoIrq<Vec<(String, u32, u64)>> = SpinLockNoIrq::new(Vec::new());

/// Make /dev/<name>, a character device node (drivers: C `rk_devfs_create`). `name`
/// may be in subdirectories ("input/event0"); they are made as needed (and stay). Before
/// /dev is mounted the node is remembered and made at mount time.
pub fn add_char_node(name: &str, mode: u32, major: u32, minor: u32) -> Result<()> {
    add_char_node_owned(name, mode, major, minor, 0, 0)
}

/// `add_char_node`, owned by `uid` and `gid` (a pty's slave belongs to whoever opened
/// /dev/ptmx).
pub fn add_char_node_owned(name: &str, mode: u32, major: u32, minor: u32, uid: u32, gid: u32) -> Result<()> {
    let valid = !name.is_empty() && name.split('/').all(|c| !c.is_empty() && c != "." && c != "..");
    if !valid { return Err(crate::syscall::errno::EINVAL); }
    let Some(root) = ROOT.lock().clone() else {
        PENDING.lock().push((String::from(name), mode, makedev(major, minor)));
        return Ok(());
    };
    let (dir, leaf) = parent_dir(&root, name, true).ok_or(crate::syscall::errno::ENOTDIR)?;
    if dir.ops.lookup(&dir, leaf).ok().flatten().is_some() { return Err(crate::syscall::errno::EEXIST); }
    let i = tmpfs::add_node(&dir, leaf, S_IFCHR | (mode & 0o7777), makedev(major, minor));
    { let mut m = i.meta.lock(); m.uid = uid; m.gid = gid; }
    purge_negative();
    Ok(())
}

/// The directory holding /dev/<name> (its directories made if `create`), and the last
/// component.
fn parent_dir<'a>(root: &InodeRef, name: &'a str, create: bool) -> Option<(InodeRef, &'a str)> {
    let (dirs, leaf) = match name.rsplit_once('/') { Some((d, l)) => (Some(d), l), None => (None, name) };
    let mut dir = root.clone();
    for c in dirs.into_iter().flat_map(|d| d.split('/')) {
        dir = match dir.ops.lookup(&dir, c).ok().flatten() {
            Some(d) if d.is_dir() => d,
            Some(_) => return None,
            None if create => tmpfs::add_dir(&dir, c, 0o755),
            None => return None,
        };
    }
    Some((dir, leaf))
}

/// Remove /dev/<name>.
pub fn remove_node(name: &str) {
    PENDING.lock().retain(|p| p.0 != name);
    let Some(root) = ROOT.lock().clone() else { return };
    let Some((dir, leaf)) = parent_dir(&root, name, false) else { return };
    if let Ok(Some(victim)) = dir.ops.lookup(&dir, leaf) {
        let _ = dir.ops.unlink(&dir, leaf, &victim);
    }
    purge_negative();
}

/// Forget cached lookups under /dev (names may have been looked up before they existed).
fn purge_negative() {
    if let Ok(p) = namei::lookup_path(&mount::root_path(), &mount::root_path(), "/dev", namei::FOLLOW) {
        super::dentry::purge_sb(&p.mnt.sb);
    }
}

/// Make the /dev tmpfs, populate it and mount it on `target`.
pub fn mount_on(target: &Path) -> Result<()> {
    let (sb, root) = tmpfs::new_instance("devtmpfs", 0, 0o755);
    for (name, mode, major, minor) in [
        ("null", 0o666, MEM_MAJOR, 3), ("zero", 0o666, MEM_MAJOR, 5), ("full", 0o666, MEM_MAJOR, 7),
        ("random", 0o666, MEM_MAJOR, 8), ("urandom", 0o666, MEM_MAJOR, 9), ("kmsg", 0o644, MEM_MAJOR, 11),
        ("tty", 0o666, TTYAUX_MAJOR, 0), ("console", 0o600, TTYAUX_MAJOR, 1), ("tty0", 0o620, TTY_MAJOR, 0),
        ("ptmx", 0o666, TTYAUX_MAJOR, crate::pty::PTMX_MINOR),
    ] {
        tmpfs::add_node(&root, name, S_IFCHR | mode, makedev(major, minor));
    }
    if crate::fbdev::present() {
        tmpfs::add_node(&root, "fb0", S_IFCHR | 0o660, makedev(crate::fbdev::FB_MAJOR, 0));
    }
    tmpfs::add_node(&root, "mem", S_IFCHR | 0o640, makedev(MEM_MAJOR, 1));
    // The caller's own descriptors (bash's <(cmd) passes /dev/fd/63).
    tmpfs::add_symlink(&root, "fd", "/proc/self/fd");
    tmpfs::add_symlink(&root, "stdin", "/proc/self/fd/0");
    tmpfs::add_symlink(&root, "stdout", "/proc/self/fd/1");
    tmpfs::add_symlink(&root, "stderr", "/proc/self/fd/2");
    tmpfs::add_dir(&root, "shm", 0o1777);
    tmpfs::add_dir(&root, "pts", 0o755);
    for (name, mode, rdev) in core::mem::take(&mut *PENDING.lock()) {
        if let Some((dir, leaf)) = parent_dir(&root, &name, true) {
            tmpfs::add_node(&dir, leaf, S_IFCHR | (mode & 0o7777), rdev);
        }
    }
    *ROOT.lock() = Some(root.clone());
    mount::mount_sb(sb, root, target, 0)?;
    add_block_devices();
    Ok(())
}

/// Remove a block device's node (its partition was dropped by a rescan).
pub fn remove_block_node(name: &str) {
    BLOCK_NODES.lock().retain(|n| n != name);
    remove_node(name);
}

/// Update the nodes' modes after a disk was unlocked (block::BlockDevice::unlock).
pub fn refresh_block_modes() {
    let Some(root) = ROOT.lock().clone() else { return };
    for d in crate::block::devices().iter().filter(|d| !d.is_gone()) {
        if let Ok(Some(n)) = root.ops.lookup(&root, &d.name()) {
            let mode = S_IFBLK | if d.read_only() { 0o440 } else { 0o660 };
            n.meta.lock().mode = mode;
        }
    }
}

/// Nodes for block devices registered since (called after probing disks).
pub fn add_block_devices() {
    let Some(root) = ROOT.lock().clone() else { return };
    for (i, d) in crate::block::devices().iter().enumerate() {
        let name = d.name();
        if d.is_gone() || name.contains('/') || BLOCK_NODES.lock().contains(&name) { continue; }
        let mode = S_IFBLK | if d.read_only() { 0o440 } else { 0o660 };
        if root.ops.lookup(&root, &name).ok().flatten().is_none() {
            tmpfs::add_node(&root, &name, mode, super::bdev::devno(i));
        }
        BLOCK_NODES.lock().push(name);
    }
    // Names may have been looked up (negatively) before the nodes existed.
    if let Some(p) = namei::lookup_path(&mount::root_path(), &mount::root_path(), "/dev", namei::FOLLOW).ok() {
        super::dentry::purge_sb(&p.mnt.sb);
    }
}
