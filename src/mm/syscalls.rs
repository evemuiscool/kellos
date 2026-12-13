//! brk, mmap, munmap, mprotect, mremap, msync, madvise, mincore, mlock(all).
use super::*;

type SysResult = Result<u64, i64>;

pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;
pub const PROT_GROWSDOWN: u64 = 0x0100_0000;
pub const PROT_GROWSUP: u64 = 0x0200_0000;

pub const MAP_SHARED: u64 = 0x01;
pub const MAP_PRIVATE: u64 = 0x02;
pub const MAP_SHARED_VALIDATE: u64 = 0x03;
pub const MAP_TYPE: u64 = 0x0f;
pub const MAP_FIXED: u64 = 0x10;
pub const MAP_ANONYMOUS: u64 = 0x20;
pub const MAP_32BIT: u64 = 0x40;
pub const MAP_GROWSDOWN: u64 = 0x100;
pub const MAP_DENYWRITE: u64 = 0x800;
pub const MAP_EXECUTABLE: u64 = 0x1000;
pub const MAP_LOCKED: u64 = 0x2000;
pub const MAP_NORESERVE: u64 = 0x4000;
pub const MAP_POPULATE: u64 = 0x8000;
pub const MAP_NONBLOCK: u64 = 0x10000;
pub const MAP_STACK: u64 = 0x20000;
pub const MAP_HUGETLB: u64 = 0x40000;
pub const MAP_SYNC: u64 = 0x80000;
pub const MAP_FIXED_NOREPLACE: u64 = 0x100000;

const MAP_KNOWN: u64 = MAP_TYPE | MAP_FIXED | MAP_ANONYMOUS | MAP_32BIT | MAP_GROWSDOWN | MAP_DENYWRITE
    | MAP_EXECUTABLE | MAP_LOCKED | MAP_NORESERVE | MAP_POPULATE | MAP_NONBLOCK | MAP_STACK | MAP_FIXED_NOREPLACE;

/// Highest address mmap hands out (room is left for the stack to grow).
pub const MMAP_TOP: u64 = STACK_TOP - STACK_GAP;

fn prot_flags(prot: u64) -> u32 {
    let mut f = 0;
    if prot & PROT_READ != 0 { f |= VM_READ; }
    if prot & PROT_WRITE != 0 { f |= VM_WRITE; }
    if prot & PROT_EXEC != 0 { f |= VM_EXEC; }
    f
}

fn mm() -> Result<MmRef, i64> { current_mm().ok_or(EINVAL) }

/// Check an (addr, len) range: page-aligned start, rounded-up length, in user space.
fn range(addr: u64, len: u64) -> Result<(u64, u64), i64> {
    if addr % PAGE != 0 { return Err(EINVAL); }
    let len = len.checked_add(PAGE - 1).ok_or(ENOMEM)? & !(PAGE - 1);
    let end = addr.checked_add(len).ok_or(ENOMEM)?;
    if addr < USER_START || end > USER_END { return Err(ENOMEM); }
    Ok((addr, end))
}

// ---------------- brk ----------------

pub fn sys_brk(addr: u64) -> SysResult {
    let mm = mm()?;
    let mut vm = mm.vm.lock();
    // Linux semantics: on failure (or a query with 0) return the current break.
    if addr == 0 || addr < vm.brk_start || addr >= MMAP_TOP { return Ok(vm.brk); }
    let old_top = page_up(vm.brk);
    let new_top = page_up(addr);
    let start = vm.brk_start;
    let mut dead = Vec::new();
    if new_top > old_top {
        if !vm.is_free(old_top, new_top) { return Ok(vm.brk); }
        // Grow the heap VMA that ends at the old break (like Linux: the program may have
        // mprotect'ed or unmapped parts of the heap, e.g. musl's guard page), else start
        // a new one there.
        match vm.vmas.range_mut(..old_top).next_back().map(|(_, v)| v) {
            Some(heap) if heap.end == old_top && heap.flags & VM_HEAP != 0 && old_top > start => heap.end = new_top,
            _ => vm.insert(Vma::new(old_top, new_top, VM_READ | VM_WRITE | VM_MAYALL | VM_HEAP)),
        }
    } else if new_top < old_top {
        dead = vm.remove_range(new_top, old_top);
        mm.zap(new_top, old_top);
    }
    vm.brk = addr;
    mm.update_total(&vm);
    let r = vm.brk;
    drop(vm);
    drop(dead);
    Ok(r)
}

// ---------------- mmap ----------------

pub fn sys_mmap(addr: u64, len: u64, prot: u64, flags: u64, fd: i64, off: u64) -> SysResult {
    if len == 0 || off % PAGE != 0 { return Err(EINVAL); }
    let len = len.checked_add(PAGE - 1).ok_or(ENOMEM)? & !(PAGE - 1);
    if len > USER_END - USER_START { return Err(ENOMEM); }
    let typ = flags & MAP_TYPE;
    if !matches!(typ, MAP_SHARED | MAP_PRIVATE | MAP_SHARED_VALIDATE) { return Err(EINVAL); }
    if typ == MAP_SHARED_VALIDATE && flags & !MAP_KNOWN != 0 { return Err(EOPNOTSUPP); }
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC) != 0 { return Err(EINVAL); }
    let shared = typ != MAP_PRIVATE;
    let fixed = flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0;
    if fixed && addr % PAGE != 0 { return Err(EINVAL); }

    let mut vflags = prot_flags(prot) | VM_MAYALL;
    if shared { vflags |= VM_SHARED | VM_MAYSHARE; }
    if flags & MAP_GROWSDOWN != 0 { vflags |= VM_GROWSDOWN; }
    if flags & MAP_LOCKED != 0 { vflags |= VM_LOCKED; }
    let mut vma = Vma::new(0, len, vflags);
    vma.pgoff = off / PAGE;
    off.checked_add(len).ok_or(EOVERFLOW)?;

    if flags & MAP_ANONYMOUS == 0 {
        let f = crate::vfs::syscalls::get_file(fd as u64)?;
        if !f.readable() { return Err(EACCES); }
        if shared {
            if !f.writable() {
                if prot & PROT_WRITE != 0 { return Err(EACCES); }
                vma.flags &= !VM_MAYWRITE;
            }
            if f.flags() & crate::vfs::O_APPEND != 0 && prot & PROT_WRITE != 0 { return Err(EACCES); }
        }
        if f.path.mnt.flags.load(Ordering::Relaxed) & crate::vfs::mount::MS_NOEXEC != 0 {
            if prot & PROT_EXEC != 0 { return Err(EPERM); }
            vma.flags &= !VM_MAYEXEC;
        }
        vma.file = Some(f.clone());
        if !f.fops.mmap_late() {
            f.fops.mmap(&f, &mut vma)?;
            if vma.mapping.is_none() && vma.pfn.is_none() && vma.ops.is_none() && vma.file.is_some() { return Err(ENODEV); }
        }
    } else if shared {
        make_shmem(&mut vma);
    } else {
        vma.pgoff = 0;
    }

    let mm = mm()?;
    let mut vm = mm.vm.lock();
    let start = if fixed {
        let (s, e) = range(addr, len)?;
        if flags & MAP_FIXED_NOREPLACE != 0 && !vm.is_free(s, e) { return Err(EEXIST); }
        s
    } else {
        let (lo, hi) = if flags & MAP_32BIT != 0 { (0x4000_0000, 0x8000_0000) } else { (MMAP_BASE, MMAP_TOP) }; // MAP_32BIT: Linux's 1-2 GiB window
        let hint = page_down(addr);
        if hint >= USER_START && hint.checked_add(len).is_some_and(|e| e <= MMAP_TOP) && vm.is_free(hint, hint + len) {
            hint
        } else {
            vm.find_free(len, lo, hi).or_else(|| vm.find_free(len, USER_START, MMAP_TOP)).ok_or(ENOMEM)?
        }
    };
    let end = start + len;
    let dead = vm.remove_range(start, end);
    mm.zap(start, end);
    vma.start = start;
    vma.end = end;
    // A C driver's mmap runs here, as on Linux: with the address known and the mmap
    // lock held (the old mapping is gone even if it fails, as on Linux).
    if let Some(f) = vma.file.clone().filter(|f| f.fops.mmap_late()) {
        let r = f.fops.mmap(&f, &mut vma).and_then(|()| {
            if vma.mapping.is_none() && vma.pfn.is_none() && vma.ops.is_none() { Err(ENODEV) } else { Ok(()) }
        });
        if let Err(e) = r {
            mm.update_total(&vm);
            drop(vm);
            drop(dead);
            drop(vma);
            return Err(e);
        }
    }
    let populate_pfn = vma.pfn.is_some();
    let populate = flags & (MAP_POPULATE | MAP_LOCKED) != 0 && flags & MAP_NONBLOCK == 0;
    let copy = if populate_pfn { Some(vma.clone()) } else { None };
    vm.insert(vma);
    let mut merged = Vec::new();
    if vm.find(start).is_some_and(|v| v.is_anon()) { vm.merge_around(start, &mut merged); vm.merge_around(end, &mut merged); }
    mm.update_total(&vm);
    let r = match &copy { Some(v) => populate_pfn_locked(&mm, v), None => Ok(()) };
    drop(vm);
    drop(dead);
    drop(merged);
    drop(copy);
    if let Err(e) = r {
        let _ = sys_munmap(start, len);
        return Err(e);
    }
    // A killed task returns from mmap with the mapping made; it never sees the result.
    if populate { let _ = fault::populate(&mm, start, end, prot & PROT_WRITE != 0 && shared); }
    Ok(start)
}

fn populate_pfn_locked(mm: &Mm, v: &Vma) -> Result<(), i64> { populate_pfn(mm, v) }

pub fn sys_munmap(addr: u64, len: u64) -> SysResult {
    if len == 0 { return Err(EINVAL); }
    let (start, end) = range(addr, len).map_err(|_| EINVAL)?;
    let mm = mm()?;
    let mut vm = mm.vm.lock();
    let dead = vm.remove_range(start, end);
    mm.zap(start, end);
    mm.update_total(&vm);
    drop(vm);
    drop(dead);
    Ok(0)
}

// ---------------- mprotect ----------------

pub fn sys_mprotect(addr: u64, len: u64, prot: u64) -> SysResult {
    if prot & !(PROT_READ | PROT_WRITE | PROT_EXEC | PROT_GROWSDOWN | PROT_GROWSUP) != 0 { return Err(EINVAL); }
    if addr % PAGE != 0 { return Err(EINVAL); }
    if len == 0 { return Ok(0); }
    let (start, mut end) = range(addr, len)?;
    let mm = mm()?;
    let mut vm = mm.vm.lock();
    let mut start = start;
    if prot & PROT_GROWSDOWN != 0 {
        // Down to the start of the (stack) VMA.
        let v = vm.find(start).ok_or(ENOMEM)?;
        if v.flags & VM_GROWSDOWN == 0 { return Err(EINVAL); }
        start = v.start;
    }
    if prot & PROT_GROWSUP != 0 { end = vm.find(end - 1).ok_or(ENOMEM)?.end; }
    if !vm.covered(start, end) { return Err(ENOMEM); }
    let want = prot_flags(prot);
    // Permission: what the mapping allows (VM_MAY*).
    for v in vm.overlapping(start, end) {
        if want & VM_WRITE != 0 && v.flags & VM_MAYWRITE == 0 { return Err(EACCES); }
        if want & VM_EXEC != 0 && v.flags & VM_MAYEXEC == 0 { return Err(EACCES); }
    }
    vm.split(start);
    vm.split(end);
    let keys: Vec<u64> = vm.vmas.range(start..end).map(|(&k, _)| k).collect();
    for k in &keys {
        let v = vm.vmas.get_mut(k).unwrap();
        v.flags = (v.flags & !VM_ACCESS) | want;
        v.recount();
        v.sync_cview();
        let (vs, ve) = (v.start, v.end);
        let (shared, special_writable) = (v.is_shared(), want & VM_WRITE != 0);
        let base = v.pte_flags();
        memory::with(|m| pt::for_each_mapped(m, mm.l4, vs, ve, |va, e| {
            let old = *e;
            let mut n = (old & (pt::ADDR | pt::ACCESSED | pt::DIRTY | pt::COW | pt::PWT | pt::PCD)) | base;
            if want & VM_WRITE != 0 {
                if old & pt::SPECIAL != 0 && special_writable { n |= pt::WRITABLE; }
                // An entry that was writable is exclusively ours: keep it so. Others stay
                // read-only; the first write copies (private) or calls mkwrite (shared).
                else if old & pt::WRITABLE != 0 { n |= pt::WRITABLE; }
                else if !shared { n |= pt::COW; }
            } else if old & pt::WRITABLE != 0 && !shared {
                // Remember it may be written in place once writable again.
                n |= pt::COW;
            }
            if n & pt::WRITABLE != 0 { n &= !pt::COW; }
            *e = n;
            pt::flush_page(mm.l4, va);
        }));
    }
    let mut dead = Vec::new();
    vm.merge_around(start, &mut dead);
    vm.merge_around(end, &mut dead);
    drop(vm);
    drop(dead);
    Ok(0)
}

// ---------------- mremap ----------------

pub const MREMAP_MAYMOVE: u64 = 1;
pub const MREMAP_FIXED: u64 = 2;

pub fn sys_mremap(old: u64, old_len: u64, new_len: u64, flags: u64, new_addr: u64) -> SysResult {
    if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0 { return Err(EINVAL); }
    if flags & MREMAP_FIXED != 0 && flags & MREMAP_MAYMOVE == 0 { return Err(EINVAL); }
    if old % PAGE != 0 || new_len == 0 || old_len == 0 { return Err(EINVAL); }
    let old_len = page_up(old_len);
    let new_len = new_len.checked_add(PAGE - 1).ok_or(ENOMEM)? & !(PAGE - 1);
    let (_, old_end) = range(old, old_len).map_err(|_| EFAULT)?;
    let mm = mm()?;
    let mut vm = mm.vm.lock();
    let v = vm.find(old).ok_or(EFAULT)?;
    if old_end > v.end { return Err(EFAULT); }
    let dontexpand = v.flags & VM_DONTEXPAND != 0;
    let v_end = v.end;
    let mut dead = Vec::new();

    let target = if flags & MREMAP_FIXED != 0 {
        let (s, e) = range(new_addr, new_len).map_err(|_| EINVAL)?;
        if s < old_end && old < e { return Err(EINVAL); }
        Some(s)
    } else { None };

    if target.is_none() {
        if new_len <= old_len {
            dead = vm.remove_range(old + new_len, old_end);
            mm.zap(old + new_len, old_end);
            mm.update_total(&vm);
            drop(vm);
            drop(dead);
            return Ok(old);
        }
        // Grow in place?
        let grow_end = old.checked_add(new_len).ok_or(ENOMEM)?;
        if v_end == old_end && !dontexpand && grow_end <= MMAP_TOP && vm.is_free(old_end, grow_end) {
            vm.split(old);
            let v = vm.vmas.get_mut(&old).unwrap();
            v.end = grow_end;
            v.sync_cview();
            mm.update_total(&vm);
            return Ok(old);
        }
        if flags & MREMAP_MAYMOVE == 0 { return Err(ENOMEM); }
    }
    if dontexpand && new_len > old_len { return Err(EFAULT); }
    // Move: [old, old_end) becomes [to, to + new_len).
    let to = match target {
        Some(s) => {
            dead.extend(vm.remove_range(s, s + new_len));
            mm.zap(s, s + new_len);
            s
        }
        None => vm.find_free(new_len, MMAP_BASE, MMAP_TOP).ok_or(ENOMEM)?,
    };
    let mut pieces = vm.remove_range(old, old_end);
    debug_assert_eq!(pieces.len(), 1);
    let mut moved = pieces.pop().ok_or(EFAULT)?;
    let keep = old_len.min(new_len);
    // Shrinking while moving: the tail goes.
    mm.zap(old + keep, old_end);
    let ok = memory::with(|m| pt::move_range(m, mm.l4, old, to, keep));
    if !ok { mm.zap(old, old + keep); }
    moved.start = to;
    moved.end = to + new_len;
    moved.sync_cview();
    vm.insert(moved);
    mm.update_total(&vm);
    drop(vm);
    drop(dead);
    if !ok { return Err(ENOMEM); }
    Ok(to)
}

// ---------------- msync ----------------

pub const MS_ASYNC: u64 = 1;
pub const MS_INVALIDATE: u64 = 2;
pub const MS_SYNC: u64 = 4;

pub fn sys_msync(addr: u64, len: u64, flags: u64) -> SysResult {
    if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0 || flags & (MS_ASYNC | MS_SYNC) == MS_ASYNC | MS_SYNC {
        return Err(EINVAL);
    }
    if addr % PAGE != 0 { return Err(EINVAL); }
    if len == 0 { return Ok(0); }
    let (start, end) = range(addr, len)?;
    let mm = mm()?;
    let mut files: Vec<FileRef> = Vec::new();
    let mut dirty = Vec::new();
    {
        let vm = mm.vm.lock();
        if !vm.covered(start, end) { return Err(ENOMEM); }
        for v in vm.overlapping(start, end) {
            if !v.is_shared() { continue; }
            let (s, e) = (v.start.max(start), v.end.min(end));
            memory::with(|m| pt::for_each_mapped(m, mm.l4, s, e, |va, en| {
                if *en & pt::DIRTY != 0 && *en & pt::SPECIAL == 0 {
                    *en &= !pt::DIRTY;
                    pt::flush_page(mm.l4, va);
                    crate::page::get_page(PhysAddr::new(pt::frame_of(*en)));
                    dirty.push(pt::frame_of(*en));
                }
            }));
            if let Some(f) = &v.file {
                if !files.iter().any(|g| Arc::ptr_eq(g, f)) { files.push(f.clone()); }
            }
        }
    }
    mark_dirty_pages(dirty);
    if flags & MS_SYNC != 0 {
        for f in &files { f.fsync(false)?; }
    }
    Ok(0)
}

// ---------------- madvise ----------------

pub const MADV_NORMAL: u64 = 0;
pub const MADV_RANDOM: u64 = 1;
pub const MADV_SEQUENTIAL: u64 = 2;
pub const MADV_WILLNEED: u64 = 3;
pub const MADV_DONTNEED: u64 = 4;
pub const MADV_FREE: u64 = 8;
pub const MADV_REMOVE: u64 = 9;
pub const MADV_DONTFORK: u64 = 10;
pub const MADV_DOFORK: u64 = 11;
pub const MADV_POPULATE_READ: u64 = 22;
pub const MADV_POPULATE_WRITE: u64 = 23;

pub fn sys_madvise(addr: u64, len: u64, advice: u64) -> SysResult {
    if addr % PAGE != 0 { return Err(EINVAL); }
    let known = matches!(advice, 0..=4 | 8..=23 | 25 | 100 | 101);
    if !known { return Err(EINVAL); }
    if len == 0 { return Ok(0); }
    let (start, end) = range(addr, len)?;
    let mm = mm()?;
    let mut vm = mm.vm.lock();
    if !vm.covered(start, end) { return Err(ENOMEM); }
    match advice {
        MADV_DONTNEED | MADV_FREE | MADV_REMOVE => {
            if vm.overlapping(start, end).any(|v| v.flags & (VM_LOCKED | VM_PFNMAP) != 0) { return Err(EINVAL); }
            // Private pages are dropped (zeros or the file's contents next time); shared
            // ones are only unmapped (their data stays in the page cache).
            mm.zap(start, end);
        }
        MADV_DONTFORK | MADV_DOFORK => {
            vm.split(start);
            vm.split(end);
            for (_, v) in vm.vmas.range_mut(start..end) {
                if advice == MADV_DONTFORK { v.flags |= VM_DONTCOPY } else { v.flags &= !VM_DONTCOPY }
            }
        }
        MADV_WILLNEED => {
            // Start reading file pages in (up to 4 MiB).
            let reads: Vec<(Arc<AddressSpace>, u64, u64)> = vm.overlapping(start, end)
                .filter_map(|v| v.mapping.clone().map(|m| (m, v.index_of(v.start.max(start)), v.index_of(v.end.min(end)))))
                .collect();
            drop(vm);
            let mut budget = 1024u64;
            for (m, a, b) in reads {
                for i in a..b {
                    if budget == 0 { break; }
                    budget -= 1;
                    if m.read_page(i, true).is_err() { break; }
                }
            }
            return Ok(0);
        }
        MADV_POPULATE_READ | MADV_POPULATE_WRITE => {
            drop(vm);
            let mut page = start;
            while page < end {
                fault::handle(&mm, page, fault::Access { write: advice == MADV_POPULATE_WRITE, ..Default::default() })
                    .map_err(|e| if e == FaultError::Oom { ENOMEM } else { EFAULT })?;
                page += PAGE;
            }
            return Ok(0);
        }
        _ => {} // hints we don't act on
    }
    drop(vm);
    Ok(0)
}

// ---------------- mincore ----------------

pub fn sys_mincore(addr: u64, len: u64, vec: u64) -> SysResult {
    if addr % PAGE != 0 { return Err(EINVAL); }
    let (start, end) = range(addr, len).map_err(|_| ENOMEM)?;
    let mm = mm()?;
    let mut out: Vec<u8> = Vec::with_capacity(((end - start) / PAGE) as usize);
    {
        let vm = mm.vm.lock();
        if !vm.covered(start, end) { return Err(ENOMEM); }
        for v in vm.overlapping(start, end) {
            let (s, e) = (v.start.max(start), v.end.min(end));
            let mut va = s;
            while va < e {
                let present = memory::with(|m| pt::is_mapped(pt::get(m, mm.l4, va)));
                let cached = !present && v.mapping.as_ref().and_then(|m| m.find_get_page(v.index_of(va)))
                    .is_some_and(|p| p.page().test(crate::page::PG_UPTODATE));
                out.push((present || cached) as u8);
                va += PAGE;
            }
        }
    }
    crate::syscall::copy_to_user(vec, &out)?;
    Ok(0)
}

// ---------------- mlock ----------------

/// Set or clear VM_LOCKED on `[start, end)` (which must be covered by VMAs): locked
/// pages are never swapped out (swap.rs).
fn set_locked(mm: &Mm, start: u64, end: u64, lock: bool) -> Result<(), i64> {
    let mut vm = mm.vm.lock();
    if !vm.covered(start, end) { return Err(ENOMEM); }
    vm.split(start);
    vm.split(end);
    for (_, v) in vm.vmas.range_mut(start..end) {
        if lock { v.flags |= VM_LOCKED; } else { v.flags &= !VM_LOCKED; }
        v.sync_cview();
    }
    let mut dead = Vec::new();
    vm.merge_around(start, &mut dead);
    vm.merge_around(end, &mut dead);
    drop(vm);
    drop(dead);
    Ok(())
}

const MLOCK_ONFAULT: u64 = 1;

/// mlock/mlock2: the range stays in memory (VM_LOCKED), and is faulted in now unless
/// MLOCK_ONFAULT.
pub fn sys_mlock(addr: u64, len: u64, flags: u64) -> SysResult {
    if flags & !MLOCK_ONFAULT != 0 { return Err(EINVAL); }
    let start = page_down(addr);
    let (start, end) = range(start, len + (addr - start))?;
    let mm = mm()?;
    set_locked(&mm, start, end, true)?;
    if flags & MLOCK_ONFAULT == 0 { fault::populate(&mm, start, end, false)?; }
    Ok(0)
}

pub fn sys_munlock(addr: u64, len: u64) -> SysResult {
    let start = page_down(addr);
    let (start, end) = range(start, len + (addr - start))?;
    let mm = mm()?;
    set_locked(&mm, start, end, false)?;
    Ok(0)
}

const MCL_CURRENT: u64 = 1;
const MCL_FUTURE: u64 = 2;
const MCL_ONFAULT: u64 = 4;

/// mlockall: lock every current mapping (MCL_CURRENT). MCL_FUTURE is accepted, but
/// mappings made later are not locked.
pub fn sys_mlockall(flags: u64) -> SysResult {
    if flags == 0 || flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 || flags == MCL_ONFAULT { return Err(EINVAL); }
    if flags & MCL_CURRENT == 0 { return Ok(0); }
    let mm = mm()?;
    let ranges: Vec<(u64, u64)> = mm.vm.lock().vmas.values().map(|v| (v.start, v.end)).collect();
    for &(s, e) in &ranges { let _ = set_locked(&mm, s, e, true); }
    if flags & MCL_ONFAULT == 0 { for (s, e) in ranges { fault::populate(&mm, s, e, false)?; } }
    Ok(0)
}

pub fn sys_munlockall() -> SysResult {
    let mm = mm()?;
    let ranges: Vec<(u64, u64)> = mm.vm.lock().vmas.values().map(|v| (v.start, v.end)).collect();
    for (s, e) in ranges { let _ = set_locked(&mm, s, e, false); }
    Ok(0)
}
