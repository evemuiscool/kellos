//! procfs: a dynamic filesystem. Nothing is stored: directories are listed and names
//! looked up from the live state (the process table, the mount table, counters), and
//! files are generated when opened. Its dentries are never cached (names come and go
//! with processes).
//!
//! /proc lists processes (thread group leaders); /proc/<pid>/task/<tid> lists their
//! threads, and /proc/<tid> works for any thread too (unlisted, like Linux).
//!
//! /proc/<pid>/{fd/N, exe, cwd, root} are "magic links": following one jumps straight
//! to the open file / program / directory (even if deleted or unreachable by name);
//! readlink shows its path.
//!
//! /proc/<pid>/fdinfo/N has a descriptor's offset, flags, mount and inode.
//!
//! /proc/sys holds a few sysctls programs read (kernel/pid_max, overflowuid, ...) and
//! vm/drop_caches, which drops clean page cache (1), unused dentries and the inodes they
//! held (2), or both (3), like Linux's.
use super::file::{DirFile, File, FileOps};
use super::inode::{InodeMeta, InodeOps, Link};
use super::mount;
use super::{FileSystem, FileSystemType, Inode, InodeRef, Result, StatFs, SuperBlock, Timespec};
use super::{S_IFDIR, S_IFLNK, S_IFREG};
use crate::process::{self, Pid};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const PROC_MAGIC: u64 = 0x9fa0;

type Gen = fn() -> Vec<u8>;

/// Files directly in /proc.
const STATIC: &[(&str, Gen)] = &[
    ("cpuinfo", cpuinfo), ("devices", super::chrdev::proc_devices), ("filesystems", filesystems),
    ("hardware", hardware), ("input", input), ("kmsg", crate::klog::snapshot), ("loadavg", loadavg), ("meminfo", meminfo),
    ("mounts", mounts), ("partitions", partitions), ("ps", ps), ("stat", stat), ("swaps", crate::mm::swap::proc_swaps),
    ("uptime", uptime), ("usb", usb), ("version", version),
];

/// /proc/sys directories: (parent index, name); 0 is /proc/sys itself.
const SYS_DIRS: &[(usize, &str)] = &[(0, "sys"), (0, "kernel"), (0, "vm"), (0, "fs"), (3, "inotify"), (1, "random")];
type SysWrite = fn(&[u8]) -> Result<()>;
/// /proc/sys files: (directory index, name, contents, what a write does).
const SYS_FILES: &[(usize, &str, Gen, Option<SysWrite>)] = &[
    (1, "ostype", || b"Linux\n".to_vec(), None),
    (1, "osrelease", || format!("{}\n", crate::abi::release()).into_bytes(), None),
    (1, "overflowgid", || b"65534\n".to_vec(), None),
    (1, "overflowuid", || b"65534\n".to_vec(), None),
    (1, "pid_max", || b"4194304\n".to_vec(), None),
    (1, "tainted", || b"0\n".to_vec(), None),
    (1, "sem", crate::ipc::sem::proc_limits, None),
    (1, "shmall", crate::ipc::shm::proc_shmmax, None),
    (1, "shmmax", crate::ipc::shm::proc_shmmax, None),
    (1, "shmmni", crate::ipc::shm::proc_shmmni, None),
    (5, "boot_id", || format!("{}\n", crate::random::boot_id()).into_bytes(), None),
    (5, "entropy_avail", || if crate::random::ready() { b"256\n".to_vec() } else { b"0\n".to_vec() }, None),
    (5, "poolsize", || b"256\n".to_vec(), None),
    (5, "uuid", || format!("{}\n", crate::random::uuid()).into_bytes(), None),
    (2, "drop_caches", || b"0\n".to_vec(), Some(drop_caches)),
    (2, "max_map_count", || b"65530\n".to_vec(), None),
    (2, "overcommit_memory", || b"0\n".to_vec(), None),
    // Not enforced (inotify is a stub).
    (4, "max_queued_events", || b"16384\n".to_vec(), None),
    (4, "max_user_instances", || b"128\n".to_vec(), None),
    (4, "max_user_watches", || b"65536\n".to_vec(), None),
];

fn drop_caches(buf: &[u8]) -> Result<()> {
    let s = core::str::from_utf8(buf).map_err(|_| EINVAL)?.trim();
    let v: u32 = s.parse().map_err(|_| EINVAL)?;
    if !(1..=4).contains(&v) { return Err(EINVAL); }
    if v & 2 != 0 { while super::dentry::shrink(4096) > 0 {} }
    if v & 1 != 0 { super::pagecache::drop_clean(); }
    Ok(())
}

const PID_FILES: &[&str] = &["cmdline", "comm", "cwd", "exe", "fd", "fdinfo", "gid_map", "maps", "mountinfo", "mounts", "net", "ns", "root", "setgroups", "smaps",
    "stat", "statm", "status", "task", "uid_map"];

#[derive(Clone, Copy)]
enum Node {
    Root,
    Static(usize),
    SelfLink,
    PidDir(Pid),
    PidFile(Pid, usize),
    FdDir(Pid),
    Fd(Pid, usize),
    /// /proc/<pid>/fdinfo and its files: offset and flags of each descriptor.
    FdInfoDir(Pid),
    FdInfo(Pid, usize),
    TaskDir(Pid),
    /// /proc/<pid>/task/<tid>: like a pid directory, without "task".
    TidDir(Pid),
    /// /proc/<pid>/ns and its links (index into `NAMESPACES`).
    NsDir(Pid),
    Ns(Pid, usize),
    /// /proc/net: a link to self/net.
    NetLink,
    /// /proc/<pid>/net and its files (index into `net::procnet::FILES`): of the
    /// process's network namespace.
    NetDir(Pid),
    NetFile(Pid, usize),
    /// /proc/asound and its files (index into `ASOUND`).
    AsoundDir,
    AsoundFile(usize),
    /// /proc/sysvipc and its files (index into `SYSVIPC`).
    SysvipcDir,
    SysvipcFile(usize),
    /// /proc/sys directories and files (indexes into `SYS_DIRS`, `SYS_FILES`).
    SysDir(usize),
    SysFile(usize),
}

/// /proc/asound.
const ASOUND: &[(&str, Gen)] = &[
    ("cards", crate::drivers::sound::proc_cards), ("pcm", crate::drivers::sound::proc_pcm),
    ("version", crate::drivers::sound::proc_version),
];

/// /proc/sysvipc.
const SYSVIPC: &[(&str, Gen)] = &[("sem", crate::ipc::sem::proc_sem), ("shm", crate::ipc::shm::proc_shm)];

/// /proc/<pid>/ns entries: (name, type shown by readlink). Their inode numbers are
/// Linux's for the initial namespaces (`ns_ref` has the others). Only types that can be
/// made: programs (Chromium, Firefox) take a name here to mean that clone can.
const NAMESPACES: &[(&str, &str)] = &[
    ("mnt", "mnt"), ("net", "net"), ("pid", "pid"), ("pid_for_children", "pid"), ("user", "user"),
];

/// The namespace a /proc/<pid>/ns file stands for.
#[derive(Clone)]
pub enum NsRef { User(crate::userns::Ns), Mnt(Option<Arc<mount::MntNs>>), Pid(crate::pidns::Ns), Net(crate::net::ns::Ns), Other }

/// Entry `i` of `NAMESPACES` for process `pid`: the namespace and its inode number.
fn ns_ref(pid: Pid, i: usize) -> Result<(NsRef, u64)> {
    Ok(match NAMESPACES[i].0 {
        "user" => { let n = process::user_ns(pid).ok_or(ENOENT)?; let ino = crate::userns::ino(&n); (NsRef::User(n), ino) }
        "mnt" => { let n = process::mnt_ns(pid).ok_or(ENOENT)?; let ino = mount::ino_of(&n); (NsRef::Mnt(n), ino) }
        "net" => { let n = process::net_ns(pid).ok_or(ENOENT)?; let ino = crate::net::ns::ino(&n); (NsRef::Net(n), ino) }
        name => {
            let (own, children) = process::pid_ns(pid).ok_or(ENOENT)?;
            let n = if name == "pid" { own } else { children };
            let ino = crate::pidns::ino(&n);
            (NsRef::Pid(n), ino)
        }
    })
}

/// The namespace an open file stands for, if it is one from /proc/<pid>/ns.
pub fn ns_of_file(f: &File) -> Option<NsRef> { f.inode.ops.as_any().downcast_ref::<nsfs::Ops>().map(|o| o.0.clone()) }

/// Is this a namespace file that can be mounted? Not a mount namespace's: one mounted in
/// itself, or two in each other, would never go away.
pub fn is_bindable_ns(i: &InodeRef) -> bool {
    i.ops.as_any().downcast_ref::<nsfs::Ops>().is_some_and(|o| !matches!(o.0, NsRef::Mnt(_) | NsRef::Other))
}

/// The namespace files /proc/<pid>/ns/* lead to (Linux's nsfs): what stat() sees.
mod nsfs {
    use super::super::inode::{InodeMeta, InodeOps};
    use super::super::mount::{self, Mount, Path};
    use super::super::{Dentry, Inode, InodeRef, Result, StatFs, SuperBlock, S_IFDIR, S_IFREG};
    use alloc::boxed::Box;
    use alloc::sync::Arc;

    const NSFS_MAGIC: u64 = 0x6e73_6673;
    /// Keeps the namespace alive while the file is open.
    pub struct Ops(pub super::NsRef);
    /// Opening one gives an empty file, for setns().
    struct NsFile;
    impl super::super::FileOps for NsFile {
        fn read(&self, _f: &super::super::File, _b: &mut [u8], _p: &mut u64) -> Result<usize> { Ok(0) }
        fn seekable(&self) -> bool { false }
    }
    impl InodeOps for Ops {
        fn file_ops(&self, _inode: &InodeRef) -> Arc<dyn super::super::FileOps> { Arc::new(NsFile) }
        fn as_any(&self) -> &dyn core::any::Any { self }
    }
    struct NsFs;
    impl super::super::FileSystem for NsFs {
        fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> { Ok(StatFs { fs_type: NSFS_MAGIC, bsize: 4096, namelen: 255, ..Default::default() }) }
        fn as_any(&self) -> &dyn core::any::Any { self }
    }
    static MNT: spin::Once<Arc<Mount>> = spin::Once::new();

    pub fn path(ns: super::NsRef, ino: u64, name: &str) -> Path {
        let m = MNT.call_once(|| {
            let sb = SuperBlock::new(mount::anon_dev(), "nsfs", NSFS_MAGIC, 4096, 0, "nsfs", Box::new(NsFs));
            let root = Inode::new(&sb, 1, InodeMeta { mode: S_IFDIR | 0o555, nlink: 2, ..Default::default() }, Box::new(Ops(super::NsRef::Other)), None);
            mount::kern_mount(sb, root)
        });
        let inode: InodeRef = Inode::new(&m.sb, ino, InodeMeta { mode: S_IFREG | 0o444, nlink: 1, ..Default::default() }, Box::new(Ops(ns)), None);
        Path { mnt: m.clone(), dentry: Dentry::new_anon(&m.sb, Some(m.root.clone()), name, inode) }
    }
}

struct ProcOps(Node);

fn ino_of(n: Node) -> u64 {
    match n {
        Node::Root => 1,
        Node::SelfLink => 2,
        Node::Static(i) => 16 + i as u64,
        Node::PidDir(p) => p << 16,
        Node::PidFile(p, i) => p << 16 | (1 + i as u64),
        Node::FdDir(p) => p << 16 | 0x100,
        Node::Fd(p, fd) => p << 16 | (0x200 + fd as u64),
        Node::TaskDir(p) => p << 16 | 0x101,
        Node::TidDir(p) => p << 16 | 0x102,
        Node::NsDir(p) => p << 16 | 0x103,
        Node::FdInfoDir(p) => p << 16 | 0x104,
        Node::FdInfo(p, fd) => p << 16 | (0x1000 + fd as u64),
        Node::Ns(p, i) => p << 16 | (0x8000 + i as u64),
        Node::NetLink => 8,
        Node::NetDir(p) => p << 16 | 0x105,
        Node::NetFile(p, i) => p << 16 | (0x180 + i as u64),
        Node::AsoundDir => 9,
        Node::AsoundFile(i) => 0x900 + i as u64,
        Node::SysvipcDir => 10,
        Node::SysvipcFile(i) => 0x980 + i as u64,
        Node::SysDir(i) => 0xa00 + i as u64,
        Node::SysFile(i) => 0xb00 + i as u64,
    }
}

fn make(sb: &Arc<SuperBlock>, n: Node) -> InodeRef {
    let mode = match n {
        Node::Root | Node::PidDir(_) | Node::FdDir(_) | Node::TaskDir(_) | Node::TidDir(_) | Node::NetDir(_) | Node::AsoundDir | Node::SysvipcDir
        | Node::SysDir(_) => S_IFDIR | 0o555,
        Node::SysFile(i) => if SYS_FILES[i].3.is_some() { S_IFREG | 0o644 } else { S_IFREG | 0o444 },
        Node::NsDir(_) => S_IFDIR | 0o511,
        Node::FdInfoDir(_) => S_IFDIR | 0o500,
        Node::FdInfo(..) => S_IFREG | 0o400,
        Node::SelfLink | Node::NetLink | Node::Fd(..) | Node::Ns(..) => S_IFLNK | 0o777,
        Node::PidFile(_, i) if matches!(PID_FILES[i], "cwd" | "exe" | "root") => S_IFLNK | 0o777,
        Node::PidFile(_, i) if PID_FILES[i] == "fd" => S_IFDIR | 0o500,
        Node::PidFile(_, i) if PID_FILES[i] == "task" => S_IFDIR | 0o555,
        Node::PidFile(_, i) if matches!(PID_FILES[i], "comm" | "uid_map" | "gid_map" | "setgroups") => S_IFREG | 0o644,
        Node::Static(_) | Node::PidFile(..) | Node::NetFile(..) | Node::AsoundFile(_) | Node::SysvipcFile(_) => S_IFREG | 0o444,
    };
    // A process's files belong to its effective uid and gid (like Linux for a dumpable
    // process), so it can read its own /proc/<pid>/fd.
    let (t, uid, gid) = match n {
        Node::PidDir(p) | Node::PidFile(p, _) | Node::FdDir(p) | Node::Fd(p, _) | Node::TaskDir(p) | Node::TidDir(p)
        | Node::NsDir(p) | Node::Ns(p, _) | Node::FdInfoDir(p) | Node::FdInfo(p, _) => process::proc_info(p)
            .map(|i| (Timespec::from_secs(crate::time::boot_unix() as i64 + (i.start_tick / 100) as i64), i.ids[1], i.ids[5]))
            .unwrap_or_else(|| (Timespec::now(), 0, 0)),
        _ => (Timespec::from_secs(crate::time::boot_unix() as i64), 0, 0),
    };
    let meta = InodeMeta { mode, uid, gid, nlink: if super::is_dir(mode) { 2 } else { 1 }, atime: t, mtime: t, ctime: t, ..Default::default() };
    Inode::new(sb, ino_of(n), meta, Box::new(ProcOps(n)), None)
}

/// A live thread, or a leader whose process still has live threads.
fn alive(pid: Pid) -> bool { process::proc_info(pid).is_some_and(|p| p.state != 'Z' || p.threads > 0) }

/// A file generated when opened, by a closure.
struct GenFile(Box<dyn Fn() -> Result<Vec<u8>> + Send + Sync>);

impl FileOps for GenFile {
    fn open(&self, f: &File) -> Result<()> {
        *f.private.lock() = Some(Box::new((self.0)()?));
        Ok(())
    }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { super::file::SnapshotFile(|| Vec::new()).read(f, buf, pos) }
    fn write(&self, _f: &File, _buf: &[u8], _pos: &mut u64) -> Result<usize> { Err(EACCES) }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        super::file::SnapshotFile(|| Vec::new()).llseek(f, pos, off, whence)
    }
}

/// A /proc/sys file: generated on open like the others; writable if it has a handler.
struct SysFile(usize);

impl FileOps for SysFile {
    fn open(&self, f: &File) -> Result<()> { let g = SYS_FILES[self.0].2; GenFile(Box::new(move || Ok(g()))).open(f) }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { super::file::SnapshotFile(|| Vec::new()).read(f, buf, pos) }
    fn write(&self, _f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let w = SYS_FILES[self.0].3.ok_or(EACCES)?;
        w(buf)?;
        Ok(buf.len())
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        super::file::SnapshotFile(|| Vec::new()).llseek(f, pos, off, whence)
    }
}

/// /proc/<pid>/comm (and task/<tid>/comm): readable, and writable to rename the
/// thread (glibc's pthread_setname_np), like prctl(PR_SET_NAME): at most 15 bytes.
struct CommFile(Pid);

impl FileOps for CommFile {
    fn open(&self, f: &File) -> Result<()> { GenFile(Box::new({ let p = self.0; move || pid_file(p, "comm", &None) })).open(f) }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { super::file::SnapshotFile(|| Vec::new()).read(f, buf, pos) }
    fn write(&self, _f: &File, buf: &[u8], _pos: &mut u64) -> Result<usize> {
        let n = buf.iter().position(|&b| b == 0 || b == b'\n').unwrap_or(buf.len()).min(15);
        let name = String::from_utf8_lossy(&buf[..n]).into_owned();
        process::with_sched(|s| s.procs.get_mut(&self.0).map(|p| p.name = name)).ok_or(ESRCH)?;
        Ok(buf.len())
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        super::file::SnapshotFile(|| Vec::new()).llseek(f, pos, off, whence)
    }
}

/// /proc/<pid>/{uid_map,gid_map,setgroups}: of the user namespace the process was in
/// when the file was opened, written with the rights of whoever opened it.
struct MapFile { name: &'static str, ns: Option<crate::userns::Ns>, opener: (crate::cred::Cred, u64) }

impl FileOps for MapFile {
    fn open(&self, f: &File) -> Result<()> {
        use crate::cred::Which;
        use crate::userns::{show_map, show_setgroups};
        let ns = self.ns.as_ref().ok_or(ESRCH)?;
        let text = match self.name {
            "uid_map" => show_map(ns, Which::User, &self.opener.0.ns),
            "gid_map" => show_map(ns, Which::Group, &self.opener.0.ns),
            _ => String::from(show_setgroups(ns)),
        };
        *f.private.lock() = Some(Box::new(text.into_bytes()));
        Ok(())
    }
    fn read(&self, f: &File, buf: &mut [u8], pos: &mut u64) -> Result<usize> { super::file::SnapshotFile(|| Vec::new()).read(f, buf, pos) }
    fn write(&self, _f: &File, buf: &[u8], pos: &mut u64) -> Result<usize> {
        use crate::cred::Which;
        use crate::userns::{current, write_map, write_setgroups};
        // All of it in one write.
        if *pos != 0 || buf.len() >= 4096 { return Err(EINVAL); }
        let (ns, (cred, caps)) = (self.ns.as_ref().ok_or(ESRCH)?, &self.opener);
        match self.name {
            "uid_map" => write_map(ns, Which::User, buf, &current(), cred, *caps)?,
            "gid_map" => write_map(ns, Which::Group, buf, &current(), cred, *caps)?,
            _ => write_setgroups(ns, buf, cred, *caps)?,
        }
        *pos += buf.len() as u64;
        Ok(buf.len())
    }
    fn llseek(&self, f: &File, pos: &mut u64, off: i64, whence: u32) -> Result<u64> {
        super::file::SnapshotFile(|| Vec::new()).llseek(f, pos, off, whence)
    }
}

impl InodeOps for ProcOps {
    /// /proc/<pid>/task has 2 links and one per thread, as on Linux: Chromium counts its
    /// threads that way before it forks, and aborts at a count of 0.
    fn getattr(&self, inode: &InodeRef) -> Result<super::Stat> {
        let mut st = inode.stat_from_meta();
        if let Node::TaskDir(p) = self.0 { st.nlink += process::with_sched(|s| s.group_threads(p).len()) as u64; }
        Ok(st)
    }
    fn lookup(&self, dir: &InodeRef, name: &str) -> Result<Option<InodeRef>> {
        let sb = &dir.sb;
        let n = match self.0 {
            Node::Root => {
                if name == "self" { Some(Node::SelfLink) }
                else if name == "net" { Some(Node::NetLink) }
                else if name == "asound" { Some(Node::AsoundDir) }
                else if name == "sysvipc" { Some(Node::SysvipcDir) }
                else if name == "sys" { Some(Node::SysDir(0)) }
                else if let Some(i) = STATIC.iter().position(|(n, _)| *n == name) { Some(Node::Static(i)) }
                else { name.parse::<Pid>().ok().and_then(|n| crate::pidns::lookup(&pid_ns_of(sb), n)).filter(|&p| p != 0 && alive(p)).map(Node::PidDir) }
            }
            Node::PidDir(p) | Node::TidDir(p) => {
                if !alive(p) { return Err(ENOENT); }
                let tid_dir = matches!(self.0, Node::TidDir(_));
                PID_FILES.iter().position(|f| *f == name && !(tid_dir && *f == "task")).map(|i| match PID_FILES[i] {
                    "fd" => Node::FdDir(p),
                    "fdinfo" => Node::FdInfoDir(p),
                    "net" => Node::NetDir(p),
                    "ns" => Node::NsDir(p),
                    "task" => Node::TaskDir(p),
                    _ => Node::PidFile(p, i),
                })
            }
            Node::TaskDir(p) => name.parse::<Pid>().ok().and_then(|n| crate::pidns::lookup(&pid_ns_of(sb), n))
                .filter(|&t| process::proc_info(t).is_some_and(|i| i.tgid == p && i.state != 'Z'))
                .map(Node::TidDir),
            Node::NsDir(p) => {
                if !alive(p) { return Err(ENOENT); }
                NAMESPACES.iter().position(|n| n.0 == name).map(|i| Node::Ns(p, i))
            }
            Node::NetDir(p) => crate::net::procnet::FILES.iter().position(|f| *f == name).map(|i| Node::NetFile(p, i)),
            Node::AsoundDir => ASOUND.iter().position(|f| f.0 == name).map(Node::AsoundFile),
            Node::SysvipcDir => SYSVIPC.iter().position(|f| f.0 == name).map(Node::SysvipcFile),
            Node::SysDir(d) => SYS_DIRS.iter().enumerate().position(|(i, &(p, n))| i != 0 && p == d && n == name).map(Node::SysDir)
                .or_else(|| SYS_FILES.iter().position(|&(p, n, ..)| p == d && n == name).map(Node::SysFile)),
            Node::FdDir(p) | Node::FdInfoDir(p) => name.parse::<usize>().ok().filter(|&fd| process::fd_file(p, fd).is_some())
                .map(|fd| if let Node::FdDir(_) = self.0 { Node::Fd(p, fd) } else { Node::FdInfo(p, fd) }),
            _ => return Err(ENOTDIR),
        };
        Ok(n.map(|n| make(sb, n)))
    }

    fn readdir(&self, dir: &InodeRef, pos: u64, emit: &mut dyn FnMut(&str, u64, u8, u64) -> bool) -> Result<()> {
        // Positions: 0 ".", 1 "..", 2.. fixed entries, 1000 + n numbered ones (pids, fds).
        let mut entries: Vec<(u64, String, u64, u8)> = Vec::new();
        entries.push((0, String::from("."), dir.ino, 4));
        entries.push((1, String::from(".."), 1, 4));
        match self.0 {
            Node::Root => {
                entries.push((2, String::from("self"), ino_of(Node::SelfLink), 10));
                entries.push((900, String::from("net"), ino_of(Node::NetLink), 10));
                entries.push((901, String::from("asound"), ino_of(Node::AsoundDir), 4));
                entries.push((903, String::from("sysvipc"), ino_of(Node::SysvipcDir), 4));
                entries.push((902, String::from("sys"), ino_of(Node::SysDir(0)), 4));
                for (i, (n, _)) in STATIC.iter().enumerate() { entries.push((3 + i as u64, String::from(*n), ino_of(Node::Static(i)), 8)); }
                let ns = pid_ns_of(&dir.sb);
                for p in process::procs_info() {
                    let nr = crate::pidns::shown_in(&ns, p.pid);
                    if nr != 0 && p.pid == p.tgid && (p.state != 'Z' || p.threads > 0) {
                        entries.push((1000 + nr, format!("{}", nr), ino_of(Node::PidDir(p.pid)), 4));
                    }
                }
            }
            Node::PidDir(p) | Node::TidDir(p) => {
                for (i, n) in PID_FILES.iter().enumerate() {
                    if *n == "task" && matches!(self.0, Node::TidDir(_)) { continue; }
                    let t = match *n { "fd" | "fdinfo" | "task" | "net" | "ns" => 4, "cwd" | "exe" | "root" => 10, _ => 8 };
                    let node = match *n { "fd" => Node::FdDir(p), "fdinfo" => Node::FdInfoDir(p), "task" => Node::TaskDir(p), "net" => Node::NetDir(p), "ns" => Node::NsDir(p), _ => Node::PidFile(p, i) };
                    entries.push((2 + i as u64, String::from(*n), ino_of(node), t));
                }
            }
            Node::NetDir(p) => {
                for (i, n) in crate::net::procnet::FILES.iter().enumerate() { entries.push((2 + i as u64, String::from(*n), ino_of(Node::NetFile(p, i)), 8)); }
            }
            Node::SysDir(d) => {
                for (i, &(p, n)) in SYS_DIRS.iter().enumerate() {
                    if i != 0 && p == d { entries.push((2 + i as u64, String::from(n), ino_of(Node::SysDir(i)), 4)); }
                }
                for (i, &(p, n, ..)) in SYS_FILES.iter().enumerate() {
                    if p == d { entries.push((100 + i as u64, String::from(n), ino_of(Node::SysFile(i)), 8)); }
                }
            }
            Node::SysvipcDir => {
                for (i, n) in SYSVIPC.iter().enumerate() { entries.push((2 + i as u64, String::from(n.0), ino_of(Node::SysvipcFile(i)), 8)); }
            }
            Node::AsoundDir => {
                for (i, n) in ASOUND.iter().enumerate() { entries.push((2 + i as u64, String::from(n.0), ino_of(Node::AsoundFile(i)), 8)); }
            }
            Node::NsDir(p) => {
                for (i, n) in NAMESPACES.iter().enumerate() { entries.push((2 + i as u64, String::from(n.0), ino_of(Node::Ns(p, i)), 10)); }
            }
            Node::FdDir(p) => {
                for fd in process::fd_list(p) { entries.push((1000 + fd as u64, format!("{}", fd), ino_of(Node::Fd(p, fd)), 10)); }
            }
            Node::FdInfoDir(p) => {
                for fd in process::fd_list(p) { entries.push((1000 + fd as u64, format!("{}", fd), ino_of(Node::FdInfo(p, fd)), 8)); }
            }
            Node::TaskDir(p) => {
                let ns = pid_ns_of(&dir.sb);
                for t in process::procs_info() {
                    let nr = crate::pidns::shown_in(&ns, t.pid);
                    if t.tgid == p && t.state != 'Z' { entries.push((1000 + nr, format!("{}", nr), ino_of(Node::TidDir(t.pid)), 4)); }
                }
            }
            _ => return Err(ENOTDIR),
        }
        for (at, name, ino, t) in entries {
            if at < pos { continue; }
            if !emit(&name, ino, t, at + 1) { break; }
        }
        Ok(())
    }

    fn get_link(&self, inode: &InodeRef) -> Result<Link> {
        match self.0 {
            // Nobody from outside this proc's namespace has a name in it.
            Node::SelfLink => match crate::pidns::shown_in(&pid_ns_of(&inode.sb), process::with_current(|p| p.tgid)) {
                0 => Err(ENOENT),
                nr => Ok(Link::Path(format!("{}", nr))),
            },
            Node::NetLink => Ok(Link::Path(String::from("self/net"))),
            Node::Fd(p, fd) => Ok(Link::Jump(process::fd_file(p, fd).ok_or(ENOENT)?.path.clone())),
            Node::Ns(p, i) => { let (ns, ino) = ns_ref(p, i)?; Ok(Link::Jump(nsfs::path(ns, ino, NAMESPACES[i].1))) }
            Node::PidFile(p, i) => match PID_FILES[i] {
                "exe" => process::exe_path(p).map(Link::Jump).ok_or(ENOENT),
                "cwd" => process::fs_context(p).map(|f| Link::Jump(f.cwd)).ok_or(ENOENT),
                "root" => process::fs_context(p).map(|f| Link::Jump(f.root)).ok_or(ENOENT),
                _ => Err(EINVAL),
            },
            _ => Err(EINVAL),
        }
    }

    fn readlink(&self, inode: &InodeRef) -> Result<String> {
        if let Node::Ns(p, i) = self.0 { return Ok(format!("{}:[{}]", NAMESPACES[i].1, ns_ref(p, i)?.1)); }
        match self.get_link(inode)? {
            Link::Path(s) => Ok(s),
            Link::Jump(p) => Ok(mount::d_path(&p, &super::current_root())),
        }
    }

    fn file_ops(&self, inode: &InodeRef) -> Arc<dyn FileOps> {
        match self.0 {
            Node::Static(i) => { let g = STATIC[i].1; Arc::new(GenFile(Box::new(move || Ok(g())))) }
            Node::SysvipcFile(i) => { let g = SYSVIPC[i].1; Arc::new(GenFile(Box::new(move || Ok(g())))) }
            Node::AsoundFile(i) => { let g = ASOUND[i].1; Arc::new(GenFile(Box::new(move || Ok(g())))) }
            Node::SysFile(i) => Arc::new(SysFile(i)),
            Node::FdInfo(p, fd) => Arc::new(GenFile(Box::new(move || fd_info(p, fd)))),
            Node::NetFile(p, i) => {
                let ns = process::net_ns(p); // as it is now, wherever the process goes
                Arc::new(GenFile(Box::new(move || Ok(crate::net::procnet::generate(ns.as_ref().ok_or(EINVAL)?, crate::net::procnet::FILES[i])))))
            }
            Node::PidFile(p, i) if PID_FILES[i] == "comm" => Arc::new(CommFile(p)),
            Node::PidFile(p, i) if matches!(PID_FILES[i], "uid_map" | "gid_map" | "setgroups") => {
                let opener = process::with_current(|c| (c.cred.clone(), c.caps[0]));
                Arc::new(MapFile { name: PID_FILES[i], ns: process::user_ns(p), opener })
            }
            Node::PidFile(p, i) => {
                let name = PID_FILES[i];
                let ns = pid_ns_of(&inode.sb);
                Arc::new(GenFile(Box::new(move || pid_file(p, name, &ns))))
            }
            _ => Arc::new(DirFile),
        }
    }

    fn cacheable(&self) -> bool { false }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

/// A process's four user ids and four group ids as the reader's user namespace has them.
fn shown_ids(ids: &[u32; 8]) -> [u32; 8] {
    use crate::cred::Which;
    let ns = crate::userns::current();
    core::array::from_fn(|i| crate::userns::shown(&ns, if i < 4 { Which::User } else { Which::Group }, ids[i]))
}

fn fd_info(pid: Pid, fd: usize) -> Result<Vec<u8>> {
    let (f, cloexec) = process::fd_entry(pid, fd).ok_or(ENOENT)?;
    let flags = f.flags() | if cloexec { super::O_CLOEXEC } else { 0 };
    let pos = *f.pos.lock();
    Ok(format!("pos:\t{}\nflags:\t0{:o}\nmnt_id:\t{}\nino:\t{}\n", pos, flags, f.path.mnt.id, f.inode.ino).into_bytes())
}

/// `ns`: the PID namespace whose numbers it shows.
fn pid_file(pid: Pid, name: &str, ns: &crate::pidns::Ns) -> Result<Vec<u8>> {
    let p = process::proc_info(pid).ok_or(ENOENT)?;
    let nr = |pid| crate::pidns::shown_in(ns, pid);
    Ok(match name {
        "cmdline" => p.cmdline,
        "comm" => format!("{}\n", p.name).into_bytes(),
        "mounts" | "mountinfo" => {
            let (ns, fs) = (process::mnt_ns(pid).ok_or(ENOENT)?, process::fs_context(pid).ok_or(EINVAL)?);
            mount::show(mount::ino_of(&ns), &fs.root, name == "mountinfo").into_bytes()
        }
        "maps" => crate::mm::proc_maps(pid, false).unwrap_or_default(),
        "smaps" => crate::mm::proc_maps(pid, true).unwrap_or_default(),
        // size resident shared text lib data dt (pages)
        "statm" => format!("{} {} 0 0 0 0 0\n", p.vm_kb / 4, p.mem_kb / 4).into_bytes(),
        // Linux reports times in USER_HZ (100) units; our tick is ~100 Hz too.
        "stat" => format!(
            "{} ({}) {} {} {} {} 0 {} {} 0 0 0 0 {} 0 0 0 20 0 {} 0 {} {} {} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 {} 0 0 0 0 0\n",
            nr(p.pid), p.name, p.state, nr(p.ppid), nr(p.pgid), nr(p.pgid), nr(crate::tty::foreground()),
            if p.kernel_thread { 0x0020_0000 } else { 0 }, // PF_KTHREAD
            p.cpu_ticks, p.threads.max(1), p.start_tick, p.vm_kb * 1024, p.mem_kb / 4, p.cpu, // field 39: processor
        ).into_bytes(),
        "status" => { let ids = shown_ids(&p.ids); format!(
            "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t{}\nNoNewPrivs:\t{}\nSeccomp:\t{}\nSeccomp_filters:\t{}\nKthread:\t{}\nAbi:\t{}\n",
            p.name, match p.state { 'R' => "R (running)", 'Z' => "Z (zombie)", 'D' => "D (disk sleep)", 'T' => "T (stopped)", _ => "S (sleeping)" },
            nr(p.tgid), nr(p.pid), nr(p.ppid), ids[0], ids[1], ids[2], ids[3], ids[4], ids[5], ids[6], ids[7],
            p.vm_kb, p.mem_kb, p.threads.max(1), p.no_new_privs as u8, p.seccomp.0, p.seccomp.1, p.kernel_thread as u8, p.abi.name(),
        ).into_bytes() }
        _ => return Err(ENOENT),
    })
}

/// The PID namespace of whoever mounted it: whose processes it shows, by its numbers.
struct ProcSb(crate::pidns::Ns);
fn pid_ns_of(sb: &SuperBlock) -> crate::pidns::Ns { sb.fs.as_any().downcast_ref::<ProcSb>().and_then(|p| p.0.clone()) }
impl FileSystem for ProcSb {
    fn statfs(&self, _sb: &SuperBlock) -> Result<StatFs> { Ok(StatFs { fs_type: PROC_MAGIC, bsize: 4096, namelen: 255, ..Default::default() }) }
    fn as_any(&self) -> &dyn core::any::Any { self }
}

pub struct ProcType;
impl FileSystemType for ProcType {
    fn name(&self) -> &'static str { "proc" }
    fn mount(&self, _source: &str, flags: u64, _data: &str) -> Result<(Arc<SuperBlock>, InodeRef)> {
        let sb = SuperBlock::new(mount::anon_dev(), "proc", PROC_MAGIC, 4096, flags, "proc", Box::new(ProcSb(crate::pidns::current())));
        let root = make(&sb, Node::Root);
        Ok((sb, root))
    }
}

pub static PROC_TYPE: ProcType = ProcType;

// ---------------- generated files ----------------

fn uptime() -> Vec<u8> {
    let ms = crate::task::timer::uptime_ms();
    format!("{}.{:02} 0.00\n", ms / 1000, (ms % 1000) / 10).into_bytes()
}

/// /proc/meminfo, straight from the frame allocator and the page cache.
pub fn meminfo() -> Vec<u8> {
    let f = crate::frame::stats();
    let shared = crate::memory::with(|m| m.shared_frames() as u64 * 4);
    let (total, free) = (f.total_frames * 4, f.free_frames * 4);
    let cached = super::pagecache::cached_pages() * 4;
    let dirty = super::pagecache::dirty_pages() * 4;
    let mapped = crate::mm::mapped_file_pages() * 4;
    let (swap_total, swap_free) = crate::mm::swap::totals();
    format!(
        "MemTotal:       {:>8} kB\nMemFree:        {:>8} kB\nMemAvailable:   {:>8} kB\nBuffers:               0 kB\nCached:         {:>8} kB\nDirty:          {:>8} kB\nMapped:         {:>8} kB\nSwapTotal:      {:>8} kB\nSwapFree:       {:>8} kB\nHeapTotal:      {:>8} kB\nHeapFree:       {:>8} kB\nShared:         {:>8} kB\nDMA32Total:     {:>8} kB\nDMA32Free:      {:>8} kB\n",
        total, free, free + cached.saturating_sub(dirty).saturating_sub(mapped), cached, dirty, mapped, swap_total * 4, swap_free * 4,
        crate::allocator::heap_size() / 1024, crate::allocator::heap_free_bytes() / 1024, shared,
        f.dma32_total * 4, f.dma32_free * 4,
    ).into_bytes()
}

fn stat() -> Vec<u8> {
    // CPU time in USER_HZ (100/s, our tick rate): ticks that found a task running count
    // as "user", time halted in idle as "idle".
    use crate::sync::percpu;
    let infos = process::procs_info();
    let per: Vec<(usize, u64, u64)> = percpu::online_cpus().map(|c| {
        let p = percpu::cpu(c);
        (c, p.busy_ticks.load(core::sync::atomic::Ordering::Relaxed), p.idle_ns.load(core::sync::atomic::Ordering::Relaxed) / 10_000_000)
    }).collect();
    let (busy, idle) = per.iter().fold((0, 0), |(b, i), &(_, pb, pi)| (b + pb, i + pi));
    let mut s = format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n", busy, idle);
    for (c, b, i) in per { s += &format!("cpu{} {} 0 0 {} 0 0 0 0 0 0\n", c, b, i); }
    let running = infos.iter().filter(|p| p.state == 'R').count();
    s += &format!("btime {}\nprocesses {}\nprocs_running {}\n", crate::time::boot_unix(), infos.len(), running);
    s.into_bytes()
}

fn loadavg() -> Vec<u8> {
    let infos = process::procs_info();
    let running = infos.iter().filter(|p| p.state == 'R' && p.pid != 0).count();
    let last = infos.iter().map(|p| p.pid).max().unwrap_or(0);
    format!("0.00 0.00 0.00 {}/{} {}\n", running, infos.len().saturating_sub(1), last).into_bytes()
}

/// /proc/mounts: the caller's.
pub fn mounts() -> Vec<u8> {
    let ns = process::try_with_current(|p| p.mnt_ns.clone()).flatten();
    mount::show(mount::ino_of(&ns), &super::current_root(), false).into_bytes()
}

fn filesystems() -> Vec<u8> {
    let mut s = String::new();
    for t in mount::fs_types() {
        s += &format!("{}\t{}\n", if t == "ext2" { "" } else { "nodev" }, t);
    }
    s.into_bytes()
}

fn version() -> Vec<u8> { format!("kellos version {} (rustc nightly) #1\n", crate::abi::release()).into_bytes() }

fn cpuinfo() -> Vec<u8> {
    use crate::sync::percpu;
    let n = percpu::online_count();
    let mut s = String::new();
    for c in percpu::online_cpus() {
        s += &format!("processor\t: {}\nvendor_id\t: kellos\nmodel name\t: x86_64\ncpu MHz\t\t: {}\nphysical id\t: 0\nsiblings\t: {}\ncore id\t\t: {}\ncpu cores\t: {}\napicid\t\t: {}\n\n",
            c, crate::time::tsc_mhz(), n, c, n, percpu::cpu(c).apic_id.load(core::sync::atomic::Ordering::Relaxed));
    }
    s.into_bytes()
}

fn usb() -> Vec<u8> { crate::drivers::usb::describe().into_bytes() }

fn input() -> Vec<u8> { crate::drivers::input::describe().into_bytes() }

fn hardware() -> Vec<u8> {
    let mut s = String::new();
    for (what, why) in crate::hw::skipped_list() { s += &format!("skipped {}: {}\n", what, why); }
    use crate::drivers::input::psmouse;
    let mouse = if !psmouse::present() { "no" } else if psmouse::has_wheel() { "yes (ImPS/2, wheel)" } else { "yes (PS/2)" };
    s += &format!("ps2 keyboard: {}\nps2 mouse: {}\nusb: {}\ntsc: {} MHz ({})\n", if crate::drivers::input::ps2::present() { "yes" } else { "no" },
        mouse, crate::drivers::usb::summary(), crate::time::tsc_mhz(), crate::time::tsc_source());
    s.into_bytes()
}

/// Block devices and partitions, like Linux's (size in KiB) plus where they came from.
fn partitions() -> Vec<u8> {
    let mut s = String::from("major minor  #blocks  name        flags\n\n");
    for (i, d) in crate::block::devices().iter().enumerate() {
        if d.is_gone() { continue; }
        // Partitions: their table entry; disks: their model.
        let desc = d.label().or_else(|| Some(d.model()).filter(|m| !m.is_empty()).map(|m| format!("model {}", m.trim())));
        s += &format!("{:>5} {:>5} {:>9}  {:<11} {}{}\n", super::bdev::BLOCK_MAJOR, i, d.sectors() / 2, d.name(),
            if d.read_only() { "ro" } else { "rw" },
            desc.map(|l| format!(" \"{}\"", l)).unwrap_or_default());
    }
    s.into_bytes()
}


fn ps() -> Vec<u8> {
    let mut s = String::from("  PID  PPID  PGID S NAME\n");
    let ns = crate::pidns::current();
    for (pid, ppid, pgid, state, name) in process::ps() {
        let [pid, ppid, pgid] = [pid, ppid, pgid].map(|p| crate::pidns::shown_in(&ns, p));
        if pid == 0 && ns.is_some() { continue; }
        s += &format!("{:>5} {:>5} {:>5} {} {}\n", pid, ppid, pgid, state, name);
    }
    s.into_bytes()
}
