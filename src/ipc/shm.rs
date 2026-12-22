//! System V shared memory: shmget, shmat, shmdt, shmctl (Linux's ipc/shm.c).
//!
//! A segment is an unnamed page-cache object, like MAP_SHARED|MAP_ANONYMOUS memory:
//! zeros until touched, never written back or swapped. An attach is an ordinary VMA of
//! it whose hooks (`Attach`) keep count, through fork, munmap, execve and exit; a VMA
//! split in two counts twice, as on Linux. IPC_RMID on an attached segment only marks
//! it (SHM_DEST) and takes its key away: it goes with its last attach.
use super::*;
use crate::mm::{self, FaultError, FaultPage, Vma, VmOps, PAGE};
use crate::process::USER_START;
use crate::sync::SpinLockNoIrq;
use crate::syscall::SysResult;
use crate::vfs::pagecache::AddressSpace;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

const SHM_LOCK: u32 = 11;
const SHM_UNLOCK: u32 = 12;
pub const SHM_STAT: u32 = 13;
pub const SHM_INFO: u32 = 14;
pub const SHM_STAT_ANY: u32 = 15;

// shmget flags.
const SHM_HUGETLB: u32 = 0o4000;
// shmat flags.
const SHM_RDONLY: u32 = 0o10000;
const SHM_RND: u32 = 0o20000;
const SHM_REMAP: u32 = 0o40000;
const SHM_EXEC: u32 = 0o100000;
// Mode bits.
const SHM_DEST: u32 = 0o1000;
const SHM_LOCKED: u32 = 0o2000;

const SHMMNI: usize = 4096;
/// Largest segment, and all of them (in pages): Linux's "no limit".
const SHMMAX: u64 = u64::MAX - (1 << 24);

struct Segment {
    perm: Perm,
    size: u64,
    pages: Arc<AddressSpace>,
    nattch: u64,
    atime: u64,
    dtime: u64,
    ctime: u64,
    cpid: i32,
    lpid: i32,
}

impl Object for Segment { fn perm(&self) -> &Perm { &self.perm } }

static SEGMENTS: SpinLockNoIrq<Ids<Segment>> = SpinLockNoIrq::new(Ids::new());

impl Segment {
    fn encode(&self, l: Layout) -> Enc {
        let mut e = Enc::new(l);
        e.perm(&self.perm).long(self.size).time(self.atime).time(self.dtime).time(self.ctime)
            .int(super::shown_pid(self.cpid) as u32).int(super::shown_pid(self.lpid) as u32).long(self.nattch).long(0).long(0);
        e
    }
}

/// The hooks of an attached segment's VMAs.
struct Attach { id: i32, key: i32, size: u64, pages: Arc<AddressSpace> }

impl VmOps for Attach {
    fn fault(&self, vma: &Vma, addr: u64, _write: bool) -> Result<FaultPage, FaultError> {
        let i = vma.index_of(addr);
        // mremap can make the mapping longer than the segment.
        if i >= self.size.div_ceil(PAGE) { return Err(FaultError::Bus(mm::BUS_ADRERR)); }
        // (The page stays: nothing takes pages out of a live segment.)
        self.pages.read_page(i, false).map(|p| FaultPage::Page(p.phys())).map_err(|_| FaultError::Oom)
    }

    fn open(&self, _vma: &Vma) {
        let pid = current_tgid();
        if let Ok(s) = SEGMENTS.lock().get(self.id) {
            s.nattch += 1;
            s.atime = now();
            s.lpid = pid;
        }
    }

    fn close(&self, _vma: &Vma) {
        let pid = current_tgid();
        let mut t = SEGMENTS.lock();
        let Ok(s) = t.get(self.id) else { return };
        s.nattch -= 1;
        s.dtime = now();
        s.lpid = pid;
        let gone = if s.nattch == 0 && s.perm.mode & SHM_DEST != 0 { t.remove(self.id) } else { None };
        drop(t);
        drop(gone);
    }

    fn name(&self) -> Option<String> { Some(format!("/SYSV{:08x} (deleted)", self.key)) }
    fn as_any(&self) -> Option<&dyn core::any::Any> { Some(self) }
}

/// The attach `v` belongs to: the segment's id and size.
fn attach_of(v: &Vma) -> Option<(i32, u64)> {
    v.ops.as_ref()?.as_any()?.downcast_ref::<Attach>().map(|a| (a.id, a.size))
}

pub fn sys_shmget(key: u64, size: u64, flags: u64) -> SysResult {
    let (key, flags) = (key as i32, flags as u32);
    let c = Caller::get();
    let pages = mm::shmem_object();
    let mut t = SEGMENTS.lock();
    if let Some(id) = t.find(key, flags, &c, |s| size <= s.size)? { return Ok(id as u64); }
    if size == 0 || size > SHMMAX { return Err(EINVAL); }
    if flags & SHM_HUGETLB != 0 { return Err(ENOMEM); } // there are no huge pages to have
    // More than there could ever be (Linux's default overcommit heuristic).
    if size.div_ceil(PAGE) > crate::frame::stats().total_frames { return Err(ENOMEM); }
    t.insert(SHMMNI, |id| Segment {
        perm: Perm::new(id, key, flags, &c), size, pages, nattch: 0, atime: 0, dtime: 0, ctime: now(), cpid: c.pid, lpid: 0,
    }).map(|id| id as u64)
}

/// shmat: returns the address. `low`: for a 64-bit program's `int 0x80`, below 2 GiB.
pub fn attach(id: i32, addr: u64, flags: u32, low: bool) -> SysResult {
    if id < 0 { return Err(EINVAL); }
    let mut addr = addr;
    if addr % PAGE != 0 {
        if flags & SHM_RND == 0 { return Err(EINVAL); }
        addr = mm::page_down(addr);
        if addr == 0 && flags & SHM_REMAP != 0 { return Err(EINVAL); }
    } else if addr == 0 && flags & SHM_REMAP != 0 { return Err(EINVAL); }
    let c = Caller::get();
    let mut want = 0o444;
    let mut vflags = mm::VM_READ | mm::VM_SHARED | mm::VM_MAYSHARE | mm::VM_MAYREAD | mm::VM_MAYEXEC;
    if flags & SHM_RDONLY == 0 { want |= 0o222; vflags |= mm::VM_WRITE | mm::VM_MAYWRITE; }
    if flags & SHM_EXEC != 0 { want |= 0o111; vflags |= mm::VM_EXEC; }
    let m = mm::current_mm().ok_or(EINVAL)?;

    let ops = {
        let mut t = SEGMENTS.lock();
        let s = t.get(id)?;
        s.perm.check(&c, want)?;
        s.nattch += 1;
        s.atime = now();
        s.lpid = c.pid;
        Arc::new(Attach { id, key: s.perm.key, size: s.size, pages: s.pages.clone() })
    };
    // From here the VMA stands for that count: dropping it takes it back.
    let len = mm::page_up(ops.size);
    let mut vma = Vma::new(0, len, vflags);
    vma.mapping = Some(ops.pages.clone());
    vma.ops = Some(ops);

    let mut vm = m.vm.lock();
    let r = if addr != 0 {
        match addr.checked_add(len) {
            Some(end) if addr >= USER_START && end <= m.layout.end && (flags & SHM_REMAP != 0 || vm.is_free(addr, end)) => Ok(addr),
            _ => Err(EINVAL),
        }
    } else if low { vm.find_free(len, 0x4000_0000, 0x8000_0000).ok_or(ENOMEM) } else { m.layout.find(&vm, len).ok_or(ENOMEM) };
    let start = match r {
        Ok(a) => a,
        Err(e) => { drop(vm); drop(vma); return Err(e); }
    };
    let dead = vm.remove_range(start, start + len);
    m.zap(start, start + len);
    vma.start = start;
    vma.end = start + len;
    vm.insert(vma);
    m.update_total(&vm);
    drop(vm);
    drop(dead);
    Ok(start)
}

/// shmdt: unmap what is left of the attach made at `addr`.
pub fn sys_shmdt(addr: u64) -> SysResult {
    if addr % PAGE != 0 { return Err(EINVAL); }
    let m = mm::current_mm().ok_or(EINVAL)?;
    let mut vm = m.vm.lock();
    // Its first piece may be gone, or it may have been split by mprotect: a piece is
    // of this attach if it is where page `pgoff` would be.
    let mut id = None;
    let ranges: Vec<(u64, u64)> = vm.vmas.range(addr..).map(|(_, v)| v)
        .filter(|v| v.start - addr == v.pgoff * PAGE)
        .filter(|v| attach_of(v).is_some_and(|(i, size)| v.start - addr < size && *id.get_or_insert(i) == i))
        .map(|v| (v.start, v.end)).collect();
    if ranges.is_empty() { return Err(EINVAL); }
    let mut dead = Vec::new();
    for (s, e) in ranges {
        dead.extend(vm.remove_range(s, e));
        m.zap(s, e);
    }
    m.update_total(&vm);
    drop(vm);
    drop(dead);
    Ok(0)
}

pub fn sys_shmctl(id: u64, cmd: u64, buf: u64, l: Layout) -> SysResult {
    let (id, cmd) = (id as i32, cmd as u32);
    if id < 0 { return Err(EINVAL); }
    let c = Caller::get();
    match cmd {
        IPC_INFO => {
            // shmmax, shmmin, shmmni, shmseg, shmall
            let cap = |v: u64| if l == Layout::Narrow { v.min(i32::MAX as u64) } else { v };
            let mut e = Enc::new(l);
            for v in [cap(SHMMAX), 1, SHMMNI as u64, SHMMNI as u64, cap(SHMMAX), 0, 0, 0, 0] { e.long(v); }
            let max = SEGMENTS.lock().max_slot();
            e.write(buf)?;
            Ok(max)
        }
        SHM_INFO => {
            let t = SEGMENTS.lock();
            let (n, tot, rss) = t.iter().fold((0, 0, 0), |(n, tot, rss), s| (n + 1, tot + s.size.div_ceil(PAGE), rss + s.pages.nrpages() as u64));
            let max = t.max_slot();
            drop(t);
            let mut e = Enc::new(l);
            e.int(n);
            if e.wide { e.int(0); }
            e.long(tot).long(rss).long(0).long(0).long(0); // swapped out, swap attempts, successes
            e.write(buf)?;
            Ok(max)
        }
        IPC_STAT | SHM_STAT | SHM_STAT_ANY => {
            let mut t = SEGMENTS.lock();
            let s = if cmd == IPC_STAT { t.get(id)? } else { t.at(id)? };
            if cmd != SHM_STAT_ANY { s.perm.check(&c, 0o444)?; }
            let (e, id) = (s.encode(l), s.perm.id);
            drop(t);
            e.write(buf)?;
            Ok(if cmd == IPC_STAT { 0 } else { id as u64 })
        }
        IPC_SET => {
            let new = NewPerm::read(buf)?;
            let mut t = SEGMENTS.lock();
            let s = t.get(id)?;
            s.perm.check_owner(&c)?;
            s.perm.set(&new);
            s.ctime = now();
            Ok(0)
        }
        IPC_RMID => {
            let mut t = SEGMENTS.lock();
            let s = t.get(id)?;
            s.perm.check_owner(&c)?;
            let gone = if s.nattch == 0 { t.remove(id) } else {
                s.perm.mode |= SHM_DEST;
                s.perm.key = IPC_PRIVATE;
                None
            };
            drop(t);
            drop(gone);
            Ok(0)
        }
        // Segments are never swapped out, so locking one only shows in its mode.
        SHM_LOCK | SHM_UNLOCK => {
            let mut t = SEGMENTS.lock();
            let s = t.get(id)?;
            if !c.capable(cred::CAP_IPC_LOCK) { s.perm.check_owner(&c)?; }
            if cmd == SHM_LOCK { s.perm.mode |= SHM_LOCKED } else { s.perm.mode &= !SHM_LOCKED }
            Ok(0)
        }
        _ => Err(EINVAL),
    }
}

/// /proc/sysvipc/shm.
pub fn proc_shm() -> Vec<u8> {
    let mut out = String::from("       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n");
    let rows: Vec<_> = SEGMENTS.lock().iter()
        .map(|s| (s.perm.clone(), s.size, s.cpid, s.lpid, s.nattch, s.atime, s.dtime, s.ctime, s.pages.nrpages() as u64 * PAGE)).collect();
    for (p, size, cpid, lpid, n, a, d, c, rss) in rows {
        out += &format!("{:10} {:10}  {:4o} {:21} {:5} {:5}  {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10} {:21} {:21}\n",
            p.key, p.id, p.mode, size, super::shown_pid(cpid), super::shown_pid(lpid), n, p.uid, p.gid, p.cuid, p.cgid, a, d, c, rss, 0);
    }
    out.into_bytes()
}

/// /proc/sys/kernel/{shmmax,shmall,shmmni}.
pub fn proc_shmmax() -> Vec<u8> { format!("{}\n", SHMMAX).into_bytes() }
pub fn proc_shmmni() -> Vec<u8> { format!("{}\n", SHMMNI).into_bytes() }
