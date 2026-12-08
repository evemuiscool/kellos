//! The VFS: an in-memory root filesystem (like tmpfs) with the ext2 disk mounted at /disk.
//!
//!   /bin    the embedded user programs (served straight from the kernel image)
//!   /etc    motd, resolv.conf
//!   /tmp    scratch space (RAM, lost on reboot)
//!   /proc   uptime, meminfo, ps, net (generated when opened)
//!   /disk   the ext2 filesystem on the second IDE disk (persistent)
use crate::syscall::errno::*;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::{Mutex, SpinLock, SpinLockNoIrq};
use spin::Once;

pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFCHR: u32 = 0o020000;

pub const O_ACCMODE: u32 = 3;
pub const O_WRONLY: u32 = 1;
pub const O_RDWR: u32 = 2;
pub const O_CREAT: u32 = 0o100;
pub const O_EXCL: u32 = 0o200;
pub const O_TRUNC: u32 = 0o1000;
pub const O_APPEND: u32 = 0o2000;
pub const O_DIRECTORY: u32 = 0o200000;
pub const O_CLOEXEC: u32 = 0o2000000;
pub const O_NONBLOCK: u32 = 0o4000;
pub const S_IFIFO: u32 = 0o010000;

pub enum FileData {
    /// Points into the kernel image (the embedded /bin programs). Copied on first write.
    Static(&'static [u8]),
    Owned(Vec<u8>),
}

impl FileData {
    pub fn bytes(&self) -> &[u8] {
        match self { FileData::Static(s) => s, FileData::Owned(v) => v }
    }
    fn make_owned(&mut self) -> &mut Vec<u8> {
        if let FileData::Static(s) = self { *self = FileData::Owned(s.to_vec()); }
        match self { FileData::Owned(v) => v, FileData::Static(_) => unreachable!() }
    }
}

pub enum NodeKind {
    File(FileData),
    Dir(BTreeMap<String, Inode>),
    /// Contents generated each time the file is opened.
    Proc(fn() -> Vec<u8>),
    /// A character device in /dev.
    Dev(Device),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Device { Null, Zero, Full, Random, Tty }

pub struct Node {
    pub ino: u64,
    pub mode: u32,
    pub kind: NodeKind,
}

pub type Inode = Arc<SpinLockNoIrq<Node>>;

static NEXT_INO: AtomicU64 = AtomicU64::new(1);
static ROOT: Once<Inode> = Once::new();
/// Inode number of /proc, whose listing also shows a directory per process.
static PROC_INO: AtomicU64 = AtomicU64::new(0);

fn new_node(mode: u32, kind: NodeKind) -> Inode {
    Arc::new(SpinLockNoIrq::new(Node { ino: NEXT_INO.fetch_add(1, Ordering::Relaxed), mode, kind }))
}

fn root() -> Inode { ROOT.get().expect("fs::init not called").clone() }

fn add(dir: &Inode, name: &str, node: Inode) {
    if let NodeKind::Dir(e) = &mut dir.lock().kind { e.insert(name.to_string(), node); }
}

fn dir() -> Inode { new_node(S_IFDIR | 0o755, NodeKind::Dir(BTreeMap::new())) }

pub fn init(programs: &[(&str, &'static [u8])]) {
    init_with_applets(programs, &[]);
}

/// Like `init`, plus BusyBox applets: /bin/<applet> is the busybox binary itself
/// (BusyBox picks the applet from argv[0]), unless we have a program of that name.
/// Like `init`, plus BusyBox: its applets fill /bin (each is the busybox binary
/// itself; BusyBox picks the applet from argv[0]), and /bin/sh is BusyBox ash.
/// rust-os's own programs are always in /usr/bin, and in /bin where BusyBox has no
/// equivalent (or ours suits rust-os better, like `ping` with ping sockets).
pub fn init_with_applets(programs: &[(&str, &'static [u8])], applets: &[&str]) {
    const OURS_WIN: &[&str] = &["ping"];
    let r = dir();
    let bin = dir();
    let usr = dir();
    let usr_bin = dir();
    let exe = |data: &'static [u8]| new_node(S_IFREG | 0o755, NodeKind::File(FileData::Static(data)));
    let busybox = programs.iter().find(|(n, _)| *n == "busybox").map(|(_, d)| *d);
    for (name, data) in programs {
        if *name != "busybox" { add(&usr_bin, name, exe(data)); }
        let shadowed = busybox.is_some() && applets.contains(name) && !OURS_WIN.contains(name);
        if !shadowed { add(&bin, name, exe(data)); }
    }
    if let Some(bb) = busybox {
        for a in applets {
            if OURS_WIN.contains(a) && programs.iter().any(|(n, _)| n == a) { continue; }
            add(&bin, a, exe(bb));
        }
    }
    add(&usr, "bin", usr_bin);
    add(&r, "usr", usr);
    let has_bash = programs.iter().any(|(n, _)| *n == "bash");
    let motd: &'static [u8] = if has_bash {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          The shell is GNU bash (BusyBox ash is /bin/sh). Python: python3. /disk: ext2 (see /proc/mounts).\n"
    } else if busybox.is_some() {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          The shell is BusyBox ash. rust-os's own tools are in /usr/bin; /disk: ext2 (see /proc/mounts).\n"
    } else {
        b"Welcome to rust-os! Programs live in /bin (try: ls /bin).\n\
          Builtins: cd, pwd, exit, help.  Supports  cmd &,  cmd > file,  cmd >> file,  cmd < file,  a | b\n"
    };
    let etc = dir();
    add(&etc, "motd", new_node(S_IFREG | 0o644, NodeKind::File(FileData::Static(motd))));
    let proc_ = dir();
    add(&proc_, "uptime", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_uptime)));
    add(&proc_, "meminfo", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_meminfo)));
    add(&proc_, "ps", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_ps)));
    add(&proc_, "net", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_net)));
    // The DNS server comes from DHCP (option 6), so resolv.conf is generated.
    add(&etc, "resolv.conf", new_node(S_IFREG | 0o444, NodeKind::Proc(etc_resolv_conf)));
    add(&proc_, "kmsg", new_node(S_IFREG | 0o444, NodeKind::Proc(crate::klog::snapshot)));
    add(&proc_, "partitions", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_partitions)));
    add(&proc_, "usb", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_usb)));
    add(&proc_, "hardware", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_hardware)));
    add(&r, "bin", bin);
    add(&r, "etc", etc.clone());
    add(&r, "tmp", new_node(S_IFDIR | 0o777, NodeKind::Dir(BTreeMap::new())));
    add(&r, "home", dir());
    add(&r, "disk", dir()); // mount point; paths below it go to ext2
    add(&proc_, "stat", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_stat)));
    add(&proc_, "loadavg", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_loadavg)));
    add(&proc_, "mounts", new_node(S_IFREG | 0o444, NodeKind::Proc(proc_mounts)));
    add(&proc_, "version", new_node(S_IFREG | 0o444, NodeKind::File(FileData::Static(b"rust-os version 0.2.0 (rustc nightly) #1\n"))));
    let f = |data: &'static [u8]| new_node(S_IFREG | 0o644, NodeKind::File(FileData::Static(data)));
    add(&etc, "passwd", f(if has_bash { b"root:x:0:0:root:/root:/bin/bash\n" } else { b"root:x:0:0:root:/root:/bin/sh\n" }));
    add(&etc, "group", f(b"root:x:0:\n"));
    add(&etc, "hostname", f(b"rust-os\n"));
    add(&etc, "shells", f(b"/bin/sh\n/bin/ash\n/bin/bash\n"));
    add(&etc, "profile", f(b"export PS1='\\w \\$ '\n\
[ -n \"$BASH_VERSION\" ] && [ -f /etc/bash.bashrc ] && . /etc/bash.bashrc\n\
cat /etc/motd\n"));
    // Interactive bash: coloured prompt, history kept on the persistent disk, the usual
    // aliases. ~/.bashrc (if any) is read last, so it can override all of this.
    add(&etc, "bash.bashrc", f(br#"export SHELL=/bin/bash
PS1='\[\e[1;32m\]\u@\h\[\e[0m\]:\[\e[1;34m\]\w\[\e[0m\]\$ '
HISTFILE=/disk/.bash_history
HISTSIZE=1000
HISTFILESIZE=5000
shopt -s histappend checkwinsize 2>/dev/null
PROMPT_COMMAND='history -a'
alias ls='ls --color=auto' ll='ls -la' la='ls -A' l='ls -CF' py=python3
[ -f ~/.bashrc ] && . ~/.bashrc
"#));
    add(&r, "root", dir());
    let dev = dir();
    for (name, d) in [("null", Device::Null), ("zero", Device::Zero), ("full", Device::Full),
                      ("random", Device::Random), ("urandom", Device::Random), ("tty", Device::Tty),
                      ("console", Device::Tty), ("tty0", Device::Tty)] {
        add(&dev, name, new_node(S_IFCHR | 0o666, NodeKind::Dev(d)));
    }
    add(&dev, "kmsg", new_node(S_IFCHR | 0o444, NodeKind::Proc(crate::klog::kmsg_records)));
    add(&r, "dev", dev);
    PROC_INO.store(proc_.lock().ino, Ordering::Relaxed);
    add(&r, "proc", proc_);
    ROOT.call_once(|| r);
}

// ---------------- paths ----------------

/// Turn `path` (absolute, or relative to `cwd`) into normalised components.
pub fn normalize(cwd: &str, path: &str) -> Vec<String> {
    let full = if path.starts_with('/') { path.to_string() } else { format!("{}/{}", cwd, path) };
    let mut parts: Vec<String> = Vec::new();
    for c in full.split('/') {
        match c {
            "" | "." => {}
            ".." => { parts.pop(); }
            c => parts.push(c.to_string()),
        }
    }
    parts
}

pub fn to_path(parts: &[String]) -> String {
    if parts.is_empty() { return "/".to_string(); }
    parts.iter().fold(String::new(), |acc, p| acc + "/" + p)
}

fn walk(parts: &[String]) -> Result<Inode, i64> {
    let mut cur = root();
    for name in parts {
        let next = match &cur.lock().kind {
            NodeKind::Dir(e) => e.get(name).cloned().ok_or(ENOENT)?,
            _ => return Err(ENOTDIR),
        };
        cur = next;
    }
    Ok(cur)
}


fn lookup_parent(cwd: &str, path: &str) -> Result<(Inode, String), i64> {
    if path.is_empty() { return Err(ENOENT); }
    let mut parts = normalize(cwd, path);
    let name = parts.pop().ok_or(EEXIST)?; // "/" itself
    let dir = walk(&parts)?;
    if !matches!(dir.lock().kind, NodeKind::Dir(_)) { return Err(ENOTDIR); }
    Ok((dir, name))
}

/// Which filesystem a path lives on.
enum Route { Ram(Vec<String>), Disk(Vec<String>), ProcPid(u64, Vec<String>) }

fn route(cwd: &str, path: &str) -> Result<Route, i64> {
    if path.is_empty() { return Err(ENOENT); }
    let parts = normalize(cwd, path);
    if parts.first().map(|s| s.as_str()) == Some("disk") && crate::ext2::mounted() {
        Ok(Route::Disk(parts[1..].to_vec()))
    } else if parts.len() >= 2 && parts[0] == "proc" {
        let pid = if parts[1] == "self" { Some(crate::process::current_pid()) } else { parts[1].parse::<u64>().ok() };
        match pid {
            Some(pid) => {
                if crate::process::proc_info(pid).filter(|_| pid != 0).is_none() { return Err(ENOENT); }
                Ok(Route::ProcPid(pid, parts[2..].to_vec()))
            }
            None => Ok(Route::Ram(parts)),
        }
    } else {
        Ok(Route::Ram(parts))
    }
}

// ---------------- /proc/<pid> ----------------

const PROC_PID_FILES: [&str; 5] = ["cmdline", "comm", "exe", "stat", "status"];

fn proc_pid_file(pid: u64, name: &str) -> Result<Vec<u8>, i64> {
    let p = crate::process::proc_info(pid).ok_or(ENOENT)?;
    let hz = crate::interrupts::TICKS_PER_SEC_X10000 / 10_000;
    // Linux reports times in USER_HZ (100) units; our tick is ~100 Hz too.
    let _ = hz;
    Ok(match name {
        "cmdline" => p.cmdline,
        "comm" => format!("{}\n", p.name).into_bytes(),
        "exe" => p.exe.into_bytes(),
        "stat" => format!(
            "{} ({}) {} {} {} {} 0 {} {} 0 0 0 0 {} 0 0 0 20 0 1 0 {} {} {} 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 0 0 0 0 0 0\n",
            p.pid, p.name, p.state, p.ppid, p.pgid, p.pgid, crate::tty::foreground(),
            if p.kernel_thread { 0x0020_0000 } else { 0 }, // PF_KTHREAD
            p.cpu_ticks, p.start_tick, p.mem_kb * 1024, p.mem_kb / 4,
        ).into_bytes(),
        "status" => format!(
            "Name:\t{}\nState:\t{}\nTgid:\t{}\nPid:\t{}\nPPid:\t{}\nUid:\t0\t0\t0\t0\nGid:\t0\t0\t0\t0\nVmSize:\t{} kB\nVmRSS:\t{} kB\nThreads:\t1\nKthread:\t{}\n",
            p.name, match p.state { 'R' => "R (running)", 'Z' => "Z (zombie)", 'D' => "D (disk sleep)", 'T' => "T (stopped)", _ => "S (sleeping)" },
            p.pid, p.pid, p.ppid, p.mem_kb, p.mem_kb, p.kernel_thread as u8,
        ).into_bytes(),
        _ => return Err(ENOENT),
    })
}

fn proc_pid_open(pid: u64, rest: &[String]) -> Result<FileKind, i64> {
    match rest {
        [] => Ok(FileKind::Listing(PROC_PID_FILES.iter().enumerate()
            .map(|(i, n)| (pid << 8 | i as u64, n.to_string(), 8)).collect())),
        [name] => Ok(FileKind::Snapshot(proc_pid_file(pid, name)?)),
        _ => Err(ENOENT),
    }
}

fn proc_pid_stat(pid: u64, rest: &[String]) -> Result<[u8; 144], i64> {
    match rest {
        [] => Ok(stat_bytes(pid << 8 | 0xff, S_IFDIR | 0o555, 0, 2)),
        [name] if PROC_PID_FILES.contains(&name.as_str()) => Ok(stat_bytes(pid << 8, S_IFREG | 0o444, 0, 1)),
        _ => Err(ENOENT),
    }
}

/// readlink(): we have no symlinks, except /proc/<pid>/exe.
pub fn readlink(cwd: &str, path: &str) -> Result<String, i64> {
    match route(cwd, path)? {
        Route::ProcPid(pid, rest) if rest.len() == 1 && rest[0] == "exe" => {
            Ok(crate::process::proc_info(pid).ok_or(ENOENT)?.exe)
        }
        _ => { exists(cwd, path)?; Err(EINVAL) } // exists, but isn't a symlink
    }
}

pub fn rename(cwd: &str, old: &str, new: &str) -> Result<(), i64> {
    match (route(cwd, old)?, route(cwd, new)?) {
        (Route::Disk(o), Route::Disk(n)) => {
            if o.is_empty() || n.is_empty() { return Err(EBUSY); }
            let (op, oname) = split_last(o)?;
            let (np, nname) = split_last(n)?;
            crate::ext2::with(|fs| {
                let od = fs.walk(&op)?;
                let nd = fs.walk(&np)?;
                if !fs.is_dir(nd)? { return Err(ENOTDIR); }
                fs.rename(od, &oname, nd, &nname)
            })
        }
        (Route::Ram(o), Route::Ram(n)) => {
            if o.is_empty() || n.is_empty() || o == ["disk"] || o == ["proc"] { return Err(EBUSY); }
            if n.len() > o.len() && n[..o.len()] == o[..] { return Err(EINVAL); } // into itself
            if o == n { return walk(&o).map(|_| ()); }
            let (od, oname) = lookup_parent(cwd, old)?;
            let (nd, nname) = lookup_parent(cwd, new)?;
            let node = match &od.lock().kind { NodeKind::Dir(e) => e.get(&oname).cloned().ok_or(ENOENT)?, _ => return Err(ENOTDIR) };
            let src_dir = matches!(node.lock().kind, NodeKind::Dir(_));
            {
                let mut ndl = nd.lock();
                let NodeKind::Dir(e) = &mut ndl.kind else { return Err(ENOTDIR) };
                if let Some(existing) = e.get(&nname) {
                    match (&existing.lock().kind, src_dir) {
                        (NodeKind::Dir(c), true) if !c.is_empty() => return Err(ENOTEMPTY),
                        (NodeKind::Dir(_), false) => return Err(EISDIR),
                        (k, true) if !matches!(k, NodeKind::Dir(_)) => return Err(ENOTDIR),
                        _ => {}
                    }
                }
                e.insert(nname, node);
            }
            if let NodeKind::Dir(e) = &mut od.lock().kind { e.remove(&oname); }
            Ok(())
        }
        (Route::ProcPid(..), _) | (_, Route::ProcPid(..)) => Err(EPERM),
        _ => Err(EXDEV), // mv falls back to copy + delete
    }
}

/// statfs(): (f_type, block size, blocks, free blocks, inodes, free inodes).
pub fn statfs(cwd: &str, path: &str) -> Result<(u64, u64, u64, u64, u64, u64), i64> {
    match route(cwd, path)? {
        Route::Disk(_) => crate::ext2::with(|fs| {
            let (ic, fi) = fs.inodes();
            Ok((0xEF53, fs.block_size() as u64, fs.total_blocks() as u64, fs.free_blocks() as u64, ic as u64, fi as u64))
        }),
        Route::ProcPid(..) => Ok((0x9fa0, 4096, 0, 0, 0, 0)),
        Route::Ram(p) => {
            walk(&p)?;
            if p.first().map(|s| s.as_str()) == Some("proc") { return Ok((0x9fa0, 4096, 0, 0, 0, 0)); }
            let total = crate::allocator::heap_size() as u64 / 4096;
            let free = crate::allocator::heap_free_bytes() as u64 / 4096;
            Ok((0x01021994, 4096, total, free, 4096, 4096 - NEXT_INO.load(Ordering::Relaxed).min(4096)))
        }
    }
}

/// Split off the last component: (parent components, name).
fn split_last(mut parts: Vec<String>) -> Result<(Vec<String>, String), i64> {
    let name = parts.pop().ok_or(EEXIST)?;
    Ok((parts, name))
}

pub fn exists(cwd: &str, path: &str) -> Result<(), i64> {
    match route(cwd, path)? {
        Route::ProcPid(pid, rest) => proc_pid_stat(pid, &rest).map(|_| ()),
        Route::Ram(p) => walk(&p).map(|_| ()),
        Route::Disk(p) => crate::ext2::with(|fs| fs.walk(&p).map(|_| ())),
    }
}

pub fn is_dir(cwd: &str, path: &str) -> Result<bool, i64> {
    match route(cwd, path)? {
        Route::ProcPid(pid, rest) => proc_pid_stat(pid, &rest).map(|_| rest.is_empty()),
        Route::Ram(p) => Ok(matches!(walk(&p)?.lock().kind, NodeKind::Dir(_))),
        Route::Disk(p) => crate::ext2::with(|fs| { let i = fs.walk(&p)?; fs.is_dir(i) }),
    }
}

pub fn mkdir(cwd: &str, path: &str) -> Result<(), i64> {
    match route(cwd, path)? {
        Route::ProcPid(..) => Err(EEXIST),
        Route::Ram(_) => {
            let (d, name) = lookup_parent(cwd, path)?;
            let mut dl = d.lock();
            let NodeKind::Dir(e) = &mut dl.kind else { return Err(ENOTDIR) };
            if e.contains_key(&name) { return Err(EEXIST); }
            e.insert(name, dir());
            Ok(())
        }
        Route::Disk(p) => {
            let (parent, name) = split_last(p)?;
            crate::ext2::with(|fs| { let d = fs.walk(&parent)?; fs.mkdir(d, &name).map(|_| ()) })
        }
    }
}

pub fn unlink(cwd: &str, path: &str, want_dir: bool) -> Result<(), i64> {
    let r = route(cwd, path)?;
    if let Route::ProcPid(..) = r { return Err(EPERM); }
    if let Route::Disk(p) = r {
        if p.is_empty() { return Err(EBUSY); } // the mount point itself
        let (parent, name) = split_last(p)?;
        return crate::ext2::with(|fs| {
            let d = fs.walk(&parent)?;
            if want_dir { fs.rmdir(d, &name) } else { fs.unlink(d, &name) }
        });
    }
    if normalize(cwd, path) == ["disk"] { return Err(EBUSY); }
    let (d, name) = lookup_parent(cwd, path)?;
    let mut dl = d.lock();
    let NodeKind::Dir(e) = &mut dl.kind else { return Err(ENOTDIR) };
    let node = e.get(&name).ok_or(ENOENT)?;
    match (&node.lock().kind, want_dir) {
        (NodeKind::Dir(c), true) if !c.is_empty() => return Err(ENOTEMPTY),
        (NodeKind::Dir(_), false) => return Err(EISDIR),
        (NodeKind::Dir(_), true) => {}
        (_, true) => return Err(ENOTDIR),
        (_, false) => {}
    }
    e.remove(&name);
    Ok(())
}

/// The bytes of an executable file (borrowed from the kernel image when possible).
pub enum Exec { Static(&'static [u8]), Owned(Vec<u8>), Shared(Arc<Vec<u8>>) }
impl Exec {
    pub fn bytes(&self) -> &[u8] { match self { Exec::Static(s) => s, Exec::Owned(v) => v, Exec::Shared(v) => v } }
}

/// Programs recently executed from the disk, by inode, most recent last. Loading an
/// 8 MB interpreter over PIO takes most of a second; this makes the second run instant.
/// Any change to the inode (ext2 write_inode) drops its entry.
static EXEC_CACHE: SpinLock<Vec<(u32, Arc<Vec<u8>>)>> = SpinLock::new(Vec::new());
const EXEC_CACHE_BYTES: usize = 24 << 20;

pub fn exec_cache_forget(ino: u32) {
    x86_64::instructions::interrupts::without_interrupts(|| EXEC_CACHE.lock().retain(|(i, _)| *i != ino));
}

fn exec_cache_get(ino: u32) -> Option<Arc<Vec<u8>>> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut c = EXEC_CACHE.lock();
        let pos = c.iter().position(|(i, _)| *i == ino)?;
        let e = c.remove(pos);
        let data = e.1.clone();
        c.push(e);
        Some(data)
    })
}

fn exec_cache_put(ino: u32, data: Arc<Vec<u8>>) {
    if data.len() > EXEC_CACHE_BYTES / 2 { return; }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut c = EXEC_CACHE.lock();
        c.retain(|(i, _)| *i != ino);
        c.push((ino, data));
        while c.iter().map(|(_, d)| d.len()).sum::<usize>() > EXEC_CACHE_BYTES { c.remove(0); }
    })
}

pub fn read_executable(cwd: &str, path: &str) -> Result<Exec, i64> {
    match route(cwd, path)? {
        Route::ProcPid(pid, rest) => {
            // /proc/<pid>/exe: the program itself (BusyBox re-executes itself this way).
            if rest.len() != 1 || rest[0] != "exe" { return Err(EACCES); }
            let exe = crate::process::proc_info(pid).ok_or(ENOENT)?.exe;
            read_executable("/", &exe)
        }
        Route::Disk(p) => crate::ext2::with(|fs| {
            let i = fs.walk(&p)?;
            if fs.is_dir(i)? { return Err(EACCES); }
            if let Some(d) = exec_cache_get(i) { return Ok(Exec::Shared(d)); }
            let d = Arc::new(fs.read_all(i)?);
            exec_cache_put(i, d.clone());
            Ok(Exec::Shared(d))
        }),
        Route::Ram(p) => {
            let node = walk(&p)?;
            let n = node.lock();
            match &n.kind {
                NodeKind::File(FileData::Static(s)) => Ok(Exec::Static(s)),
                NodeKind::File(FileData::Owned(v)) => Ok(Exec::Owned(v.clone())),
                _ => Err(EACCES),
            }
        }
    }
}

// ---------------- open files ----------------

pub enum FileKind {
    Tty,
    File(Inode),
    Dir(Inode),
    /// A /proc file: contents captured at open time.
    Snapshot(Vec<u8>),
    DiskFile(u32),
    DiskDir(u32),
    /// A network socket (id in the net stack).
    Socket(u32),
    PipeRead(crate::pipe::PipeRef),
    PipeWrite(crate::pipe::PipeRef),
    /// A generated directory (/proc/<pid>): (inode, name, DT_ type) entries.
    Listing(Vec<(u64, String, u8)>),
    Dev(Device),
}

pub struct OpenFile {
    pub kind: FileKind,
    pub offset: u64,
    pub flags: u32,
    /// Absolute path it was opened by (for *at() calls relative to a directory fd).
    pub path: String,
}

pub type FileRef = Arc<Mutex<OpenFile>>;

pub fn open_tty() -> FileRef {
    Arc::new(Mutex::new(OpenFile { kind: FileKind::Tty, offset: 0, flags: O_RDWR, path: "/dev/tty".into() }))
}

fn open_disk(parts: Vec<String>, flags: u32) -> Result<FileKind, i64> {
    let writable = flags & O_ACCMODE != 0;
    crate::ext2::with(|fs| {
        let ino = match fs.walk(&parts) {
            Ok(i) => {
                if flags & O_CREAT != 0 && flags & O_EXCL != 0 { return Err(EEXIST); }
                i
            }
            Err(ENOENT) if flags & O_CREAT != 0 => {
                let (parent, name) = split_last(parts.clone())?;
                let d = fs.walk(&parent)?;
                fs.create(d, &name, 0o644)?
            }
            Err(e) => return Err(e),
        };
        if fs.is_dir(ino)? {
            if writable { return Err(EISDIR); }
            return Ok(FileKind::DiskDir(ino));
        }
        if flags & O_DIRECTORY != 0 { return Err(ENOTDIR); }
        if flags & O_TRUNC != 0 && writable { fs.truncate(ino)?; }
        Ok(FileKind::DiskFile(ino))
    })
}

pub fn open(cwd: &str, path: &str, flags: u32) -> Result<FileRef, i64> {
    let abs = to_path(&normalize(cwd, path));
    match route(cwd, path)? {
        Route::Disk(parts) => {
            let kind = open_disk(parts, flags)?;
            return Ok(Arc::new(Mutex::new(OpenFile { kind, offset: 0, flags, path: abs })));
        }
        Route::ProcPid(pid, rest) => {
            if flags & O_ACCMODE != 0 { return Err(EACCES); }
            let kind = proc_pid_open(pid, &rest)?;
            return Ok(Arc::new(Mutex::new(OpenFile { kind, offset: 0, flags, path: abs })));
        }
        Route::Ram(_) => {}
    }
    let writable = flags & O_ACCMODE != 0;
    let node = match walk(&normalize(cwd, path)) {
        Ok(n) => {
            if flags & O_CREAT != 0 && flags & O_EXCL != 0 { return Err(EEXIST); }
            n
        }
        Err(ENOENT) if flags & O_CREAT != 0 => {
            let (d, name) = lookup_parent(cwd, path)?;
            let n = new_node(S_IFREG | 0o644, NodeKind::File(FileData::Owned(Vec::new())));
            add(&d, &name, n.clone());
            n
        }
        Err(e) => return Err(e),
    };
    let proc_gen;
    let kind = {
        let mut n = node.lock();
        match &mut n.kind {
            NodeKind::Dir(_) => {
                if writable { return Err(EISDIR); }
                FileKind::Dir(node.clone())
            }
            NodeKind::Dev(Device::Tty) => FileKind::Tty,
            NodeKind::Dev(d) => FileKind::Dev(*d),
            NodeKind::Proc(g) => {
                if writable { return Err(EACCES); }
                proc_gen = *g;
                drop(n);
                FileKind::Snapshot(proc_gen())
            }
            NodeKind::File(data) => {
                if flags & O_DIRECTORY != 0 { return Err(ENOTDIR); }
                if flags & O_TRUNC != 0 && writable { *data = FileData::Owned(Vec::new()); }
                FileKind::File(node.clone())
            }
        }
    };
    Ok(Arc::new(Mutex::new(OpenFile { kind, offset: 0, flags, path: abs })))
}

fn copy_out(src: &[u8], offset: &mut u64, out: &mut [u8]) -> usize {
    let start = (*offset as usize).min(src.len());
    let n = out.len().min(src.len() - start);
    out[..n].copy_from_slice(&src[start..start + n]);
    *offset += n as u64;
    n
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        // The last descriptor referring to a socket is gone.
        match &self.kind {
            FileKind::Socket(id) => crate::net::close(*id),
            FileKind::PipeRead(p) => crate::pipe::close_end(p, false),
            FileKind::PipeWrite(p) => crate::pipe::close_end(p, true),
            _ => {}
        }
    }
}

impl OpenFile {
    pub fn truncate(&mut self, len: u64) -> Result<(), i64> {
        if self.flags & O_ACCMODE == 0 { return Err(EINVAL); }
        match &self.kind {
            FileKind::File(n) => {
                let mut n = n.lock();
                if let NodeKind::File(d) = &mut n.kind { d.make_owned().resize(len as usize, 0); }
                Ok(())
            }
            FileKind::DiskFile(ino) => crate::ext2::with(|fs| fs.truncate_to(*ino, len)),
            _ => Err(EINVAL),
        }
    }

    pub fn socket(id: u32) -> FileRef {
        Arc::new(Mutex::new(OpenFile { kind: FileKind::Socket(id), offset: 0, flags: O_RDWR, path: String::new() }))
    }
    /// (read end, write end) of a new pipe.
    pub fn pipe(flags: u32) -> (FileRef, FileRef) {
        let p = crate::pipe::new();
        let flags = flags & O_NONBLOCK;
        (Arc::new(Mutex::new(OpenFile { kind: FileKind::PipeRead(p.clone()), offset: 0, flags, path: String::new() })),
         Arc::new(Mutex::new(OpenFile { kind: FileKind::PipeWrite(p), offset: 0, flags: flags | O_WRONLY, path: String::new() })))
    }
    /// The pipe behind this file, and whether this is its write end.
    pub fn pipe_end(&self) -> Option<(crate::pipe::PipeRef, bool)> {
        match &self.kind {
            FileKind::PipeRead(p) => Some((p.clone(), false)),
            FileKind::PipeWrite(p) => Some((p.clone(), true)),
            _ => None,
        }
    }
    pub fn socket_id(&self) -> Option<u32> {
        if let FileKind::Socket(id) = self.kind { Some(id) } else { None }
    }

    pub fn is_tty(&self) -> bool { matches!(self.kind, FileKind::Tty) }

    pub fn read(&mut self, out: &mut [u8]) -> Result<usize, i64> {
        if self.flags & O_ACCMODE == O_WRONLY { return Err(EBADF); }
        match &self.kind {
            FileKind::File(n) => {
                let n = n.lock();
                let NodeKind::File(d) = &n.kind else { return Err(EINVAL) };
                Ok(copy_out(d.bytes(), &mut self.offset, out))
            }
            FileKind::Snapshot(v) => Ok(copy_out(v, &mut self.offset, out)),
            FileKind::DiskFile(ino) => {
                let n = crate::ext2::with(|fs| fs.read(*ino, self.offset, out))?;
                self.offset += n as u64;
                Ok(n)
            }
            FileKind::Dir(_) | FileKind::DiskDir(_) | FileKind::Listing(_) => Err(EISDIR),
            FileKind::Dev(Device::Null) => Ok(0),
            FileKind::Dev(Device::Zero) | FileKind::Dev(Device::Full) => { out.fill(0); Ok(out.len()) }
            FileKind::Dev(Device::Random) => {
                for chunk in out.chunks_mut(8) {
                    let r = crate::syscall::rand_u64().to_le_bytes();
                    chunk.copy_from_slice(&r[..chunk.len()]);
                }
                Ok(out.len())
            }
            _ => Err(EINVAL), // tty, sockets, pipes: handled in the syscall layer
        }
    }

    pub fn write(&mut self, data: &[u8]) -> Result<usize, i64> {
        if self.flags & O_ACCMODE == 0 { return Err(EBADF); }
        match &self.kind {
            FileKind::File(n) => {
                let mut n = n.lock();
                let NodeKind::File(d) = &mut n.kind else { return Err(EINVAL) };
                let v = d.make_owned();
                if self.flags & O_APPEND != 0 { self.offset = v.len() as u64; }
                let start = self.offset as usize;
                let end = start + data.len();
                if v.len() < end { v.resize(end, 0); }
                v[start..end].copy_from_slice(data);
                self.offset = end as u64;
                Ok(data.len())
            }
            FileKind::DiskFile(ino) => {
                let ino = *ino;
                let append = self.flags & O_APPEND != 0;
                let off = self.offset;
                let n = crate::ext2::with(|fs| {
                    let off = if append { fs.stat(ino)?.size } else { off };
                    fs.write(ino, off, data).map(|n| (off, n))
                })?;
                self.offset = n.0 + n.1 as u64;
                Ok(n.1)
            }
            FileKind::Dir(_) | FileKind::DiskDir(_) => Err(EISDIR),
            FileKind::Dev(Device::Full) => Err(ENOSPC),
            FileKind::Dev(_) => Ok(data.len()), // null, zero, random: discard
            _ => Err(EBADF),
        }
    }

    fn size(&self) -> u64 {
        match &self.kind {
            FileKind::File(n) | FileKind::Dir(n) => node_size(&n.lock()),
            FileKind::Snapshot(v) => v.len() as u64,
            FileKind::DiskFile(i) | FileKind::DiskDir(i) => crate::ext2::with(|fs| fs.stat(*i)).map(|s| s.size).unwrap_or(0),
            FileKind::Tty | FileKind::Socket(_) | FileKind::PipeRead(_) | FileKind::PipeWrite(_) | FileKind::Listing(_) | FileKind::Dev(_) => 0,
        }
    }

    pub fn seek(&mut self, off: i64, whence: u64) -> Result<u64, i64> {
        if matches!(self.kind, FileKind::Tty | FileKind::Socket(_) | FileKind::PipeRead(_) | FileKind::PipeWrite(_)) {
            return Err(ESPIPE);
        }
        let base = match whence {
            0 => 0,
            1 => self.offset as i64,
            2 => self.size() as i64,
            _ => return Err(EINVAL),
        };
        let new = base.checked_add(off).filter(|&n| n >= 0).ok_or(EINVAL)?;
        self.offset = new as u64;
        Ok(self.offset)
    }

    pub fn stat(&self) -> [u8; 144] {
        match &self.kind {
            FileKind::File(n) | FileKind::Dir(n) => node_stat(&n.lock()),
            FileKind::Snapshot(v) => stat_bytes(0, S_IFREG | 0o444, v.len() as u64, 1),
            FileKind::Tty => stat_bytes(0, S_IFCHR | 0o620, 0, 1),
            FileKind::Socket(_) => stat_bytes(0, 0o140777, 0, 1),
            FileKind::Listing(_) => stat_bytes(0xff, S_IFDIR | 0o555, 0, 2),
            FileKind::Dev(d) => stat_bytes(0x100 + *d as u64, S_IFCHR | 0o666, 0, 1),
            FileKind::PipeRead(_) | FileKind::PipeWrite(_) => stat_bytes(0, S_IFIFO | 0o600, 0, 1),
            FileKind::DiskFile(i) | FileKind::DiskDir(i) => disk_stat(*i).unwrap_or([0; 144]),
        }
    }

    /// Fill `out` with `struct linux_dirent64` records; the offset is an entry index.
    pub fn getdents(&mut self, out: &mut [u8]) -> Result<usize, i64> {
        let mut list: Vec<(u64, u8, String)> = Vec::new();
        match &self.kind {
            FileKind::Dir(d) => {
                let d = d.lock();
                let NodeKind::Dir(entries) = &d.kind else { return Err(ENOTDIR) };
                list.push((d.ino, 4, ".".into()));
                list.push((d.ino, 4, "..".into()));
                for (name, node) in entries {
                    let n = node.lock();
                    let t = if matches!(n.kind, NodeKind::Dir(_)) { 4 } else { 8 }; // DT_DIR / DT_REG
                    list.push((n.ino, t, name.clone()));
                }
                if d.ino == PROC_INO.load(Ordering::Relaxed) {
                    list.push((0xfe, 4, "self".into()));
                    for p in crate::process::procs_info() {
                        if p.pid != 0 && p.state != 'Z' { list.push((p.pid << 8 | 0xff, 4, format!("{}", p.pid))); }
                    }
                }
            }
            FileKind::Listing(entries) => {
                list.push((1, 4, ".".into()));
                list.push((1, 4, "..".into()));
                for (ino, name, t) in entries { list.push((*ino, *t, name.clone())); }
            }
            FileKind::DiskDir(ino) => {
                for (name, i, ft) in crate::ext2::with(|fs| fs.dir_entries(*ino))? {
                    // ext2 file types: 1 = regular, 2 = directory -> DT_REG / DT_DIR
                    list.push((i as u64, if ft == 2 { 4 } else { 8 }, name));
                }
            }
            _ => return Err(ENOTDIR),
        }
        let mut pos = 0;
        for (i, (ino, t, name)) in list.iter().enumerate().skip(self.offset as usize) {
            let name = name.as_str();
            let reclen = (19 + name.len() + 1 + 7) & !7;
            if pos + reclen > out.len() {
                if pos == 0 { return Err(EINVAL); }
                break;
            }
            let rec = &mut out[pos..pos + reclen];
            rec.fill(0);
            rec[0..8].copy_from_slice(&ino.to_le_bytes());
            rec[8..16].copy_from_slice(&((i + 1) as i64).to_le_bytes());
            rec[16..18].copy_from_slice(&(reclen as u16).to_le_bytes());
            rec[18] = *t;
            rec[19..19 + name.len()].copy_from_slice(name.as_bytes());
            pos += reclen;
            self.offset = i as u64 + 1;
        }
        Ok(pos)
    }
}

fn node_size(n: &Node) -> u64 {
    match &n.kind {
        NodeKind::File(d) => d.bytes().len() as u64,
        NodeKind::Dir(e) => e.len() as u64,
        NodeKind::Proc(_) | NodeKind::Dev(_) => 0,
    }
}

fn node_stat(n: &Node) -> [u8; 144] {
    let nlink = if matches!(n.kind, NodeKind::Dir(_)) { 2 } else { 1 };
    stat_bytes(n.ino, n.mode, node_size(n), nlink)
}

pub fn stat_path(cwd: &str, path: &str) -> Result<[u8; 144], i64> {
    match route(cwd, path)? {
        Route::ProcPid(pid, rest) => proc_pid_stat(pid, &rest),
        Route::Ram(p) => Ok(node_stat(&walk(&p)?.lock())),
        Route::Disk(p) => { let i = crate::ext2::with(|fs| fs.walk(&p))?; disk_stat(i) }
    }
}

fn disk_stat(ino: u32) -> Result<[u8; 144], i64> {
    let st = crate::ext2::with(|fs| fs.stat(ino))?;
    let mut b = stat_bytes(ino as u64, st.mode as u32, st.size, st.links as u64);
    b[0..8].copy_from_slice(&2u64.to_le_bytes()); // a different st_dev than the root fs
    for off in [72, 88, 104] { b[off..off + 8].copy_from_slice(&(st.mtime as u64).to_le_bytes()); }
    Ok(b)
}

/// Linux x86_64 `struct stat` (144 bytes).
fn stat_bytes(ino: u64, mode: u32, size: u64, nlink: u64) -> [u8; 144] {
    let mut b = [0u8; 144];
    b[0..8].copy_from_slice(&1u64.to_le_bytes()); // st_dev
    b[8..16].copy_from_slice(&ino.to_le_bytes());
    b[16..24].copy_from_slice(&nlink.to_le_bytes());
    b[24..28].copy_from_slice(&mode.to_le_bytes());
    // st_uid, st_gid = 0 (root)
    b[48..56].copy_from_slice(&size.to_le_bytes());
    b[56..64].copy_from_slice(&4096u64.to_le_bytes()); // st_blksize
    let t = crate::time::boot_unix();
    for off in [72, 88, 104] { b[off..off + 8].copy_from_slice(&t.to_le_bytes()); } // a/m/ctime
    b[64..72].copy_from_slice(&size.div_ceil(512).to_le_bytes()); // st_blocks
    b
}

// ---------------- /proc ----------------

fn proc_uptime() -> Vec<u8> {
    let ms = crate::task::timer::uptime_ms();
    format!("{}.{:02} 0.00\n", ms / 1000, (ms % 1000) / 10).into_bytes()
}

pub fn proc_meminfo() -> Vec<u8> {
    // Straight from the buddy frame allocator: total = RAM it manages, free = frames on
    // its free lists (nothing is cached, so available == free).
    let f = crate::frame::stats();
    let shared = crate::memory::with(|m| m.shared_frames() as u64 * 4);
    let (total, free) = (f.total_frames * 4, f.free_frames * 4);
    format!(
        "MemTotal:       {:>8} kB\nMemFree:        {:>8} kB\nMemAvailable:   {:>8} kB\nBuffers:               0 kB\nCached:                0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\nHeapTotal:      {:>8} kB\nHeapFree:       {:>8} kB\nShared:         {:>8} kB\nDMA32Total:     {:>8} kB\nDMA32Free:      {:>8} kB\n",
        total, free, free,
        crate::allocator::heap_size() / 1024, crate::allocator::heap_free_bytes() / 1024, shared,
        f.dma32_total * 4, f.dma32_free * 4,
    ).into_bytes()
}

fn proc_stat() -> Vec<u8> {
    // CPU time in USER_HZ (100/s, about our tick rate): user processes vs idle (pid 0).
    let infos = crate::process::procs_info();
    let idle = infos.iter().find(|p| p.pid == 0).map(|p| p.cpu_ticks).unwrap_or(0);
    let user: u64 = infos.iter().filter(|p| p.pid != 0).map(|p| p.cpu_ticks).sum();
    format!("cpu  {} 0 0 {} 0 0 0 0 0 0\ncpu0 {} 0 0 {} 0 0 0 0 0 0\nbtime {}\nprocesses {}\nprocs_running 1\n",
        user, idle, user, idle, crate::time::boot_unix(), infos.len()).into_bytes()
}

fn proc_loadavg() -> Vec<u8> {
    let infos = crate::process::procs_info();
    let running = infos.iter().filter(|p| p.state == 'R' && p.pid != 0).count();
    let last = infos.iter().map(|p| p.pid).max().unwrap_or(0);
    format!("0.00 0.00 0.00 {}/{} {}\n", running, infos.len() - 1, last).into_bytes()
}

fn proc_mounts() -> Vec<u8> {
    let mut s = String::from("rootfs / ramfs rw 0 0\nproc /proc proc rw 0 0\n");
    if let Some((dev, ro)) = crate::ext2::mount_info() { s += &format!("/dev/{} /disk ext2 {} 0 0\n", dev, if ro { "ro" } else { "rw" }); }
    s.into_bytes()
}

fn proc_usb() -> Vec<u8> { crate::usb::describe().into_bytes() }

fn proc_hardware() -> Vec<u8> {
    let mut s = String::new();
    for (what, why) in crate::hw::skipped_list() { s += &format!("skipped {}: {}\n", what, why); }
    s += &format!("ps2 keyboard: {}\nusb: {}\ntsc: {} MHz ({})\n", if crate::ps2::present() { "yes" } else { "no" },
        crate::usb::summary(), crate::time::tsc_mhz(), crate::time::tsc_source());
    s.into_bytes()
}

fn etc_resolv_conf() -> Vec<u8> {
    match crate::net::dns_server() {
        Some(ip) => format!("nameserver {}\n", crate::net::fmt_ip(ip)).into_bytes(),
        None => b"# no DNS server yet (waiting for DHCP)\n".to_vec(),
    }
}

/// Block devices and partitions, like Linux's (size in KiB) plus where they came from.
fn proc_partitions() -> Vec<u8> {
    let mut s = String::from("major minor  #blocks  name        flags\n\n");
    for (i, d) in crate::block::devices().iter().enumerate() {
        s += &format!("{:>5} {:>5} {:>9}  {:<11} {}{}\n", 8, i, d.sectors() / 2, d.name(),
            if d.read_only() { "ro" } else { "rw" },
            d.label().map(|l| format!(" \"{}\"", l)).unwrap_or_default());
    }
    s.into_bytes()
}

fn proc_net() -> Vec<u8> {
    crate::net::describe().into_bytes()
}

fn proc_ps() -> Vec<u8> {
    let mut s = String::from("  PID  PPID  PGID S NAME\n");
    for (pid, ppid, pgid, state, name) in crate::process::ps() {
        s += &format!("{:>5} {:>5} {:>5} {} {}\n", pid, ppid, pgid, state, name);
    }
    s.into_bytes()
}
