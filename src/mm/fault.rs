//! Page faults: fill in a page of a VMA on first touch, copy on write, grow the stack.
//!
//! The handler runs in the faulting task (user mode faults, and the kernel touching user
//! memory through `fault_in`), with interrupts on and nothing locked, so it may sleep
//! for I/O. It takes the address space's VMA lock for the whole fault; the page tables
//! are only touched under `memory::MEMORY` (never held across I/O).
use super::*;
use crate::page::{self, PG_ANON, PG_COW};
use crate::vfs::pagecache::PageRef;

/// What the access was.
#[derive(Clone, Copy, Debug, Default)]
pub struct Access {
    pub write: bool,
    pub exec: bool,
    /// The kernel itself (exec's loader zeroing bss): ignore the VMA's permissions.
    pub force: bool,
}

/// Pages mapped around a read fault of a file page (if already cached): Linux's
/// fault-around, so walking through a mapped file doesn't fault on every page.
const FAULT_AROUND: u64 = 16;

pub static FAULTS: AtomicU64 = AtomicU64::new(0);
pub static MAJOR_FAULTS: AtomicU64 = AtomicU64::new(0);

/// Resolve a fault at `addr` in `mm`.
pub fn handle(mm: &Mm, addr: u64, acc: Access) -> Result<(), FaultError> {
    FAULTS.fetch_add(1, Ordering::Relaxed);
    if !(USER_START..USER_END).contains(&addr) { return Err(FaultError::Segv(SEGV_MAPERR)); }
    // Keep the free-frame reserve up before taking locks that can't reclaim.
    if crate::frame::free_frames() < pagecache::low_watermark() { pagecache::ensure_free(16); }
    let mut vm = mm.vm.lock();
    handle_locked(mm, &mut vm, addr, acc)
}

/// `handle` with the VMA lock already held (C drivers' handle_mm_fault and
/// get_user_pages: Linux's callers hold the mmap lock).
pub fn handle_locked(mm: &Mm, vm: &mut VmState, addr: u64, acc: Access) -> Result<(), FaultError> {
    if !(USER_START..USER_END).contains(&addr) { return Err(FaultError::Segv(SEGV_MAPERR)); }
    let page = page_down(addr);
    if vm.find(addr).is_none() { grow_stack(vm, addr)?; mm.update_total(vm); }
    let vma = vm.find(addr).ok_or(FaultError::Segv(SEGV_MAPERR))?;
    if !acc.force {
        let need = if acc.write { VM_WRITE } else if acc.exec { VM_EXEC } else { VM_READ };
        // Write implies read; x86 can't map write-only or exec-only.
        if vma.flags & need == 0 || vma.flags & VM_ACCESS == 0 { return Err(FaultError::Segv(SEGV_ACCERR)); }
    }
    let e = memory::with(|m| pt::get(m, mm.l4, page));
    if e & pt::PRESENT != 0 {
        if acc.write && e & pt::WRITABLE == 0 { return write_protect_fault(mm, vma, page, e); }
        // Spurious (a stale TLB entry): just retry.
        pt::flush_page(mm.l4, page);
        return Ok(());
    }
    if pt::is_mapped(e) {
        // PROT_NONE entry but the VMA allows access now (forced kernel access).
        memory::with(|m| if let Some(en) = pt::entry(m, mm.l4, page, false) {
            *en = (*en & !pt::PROTNONE) | pt::PRESENT;
            pt::flush_page(mm.l4, page);
        });
        return if acc.write { handle_locked_retry(mm, vma, page) } else { Ok(()) };
    }
    if pt::is_swap(e) { return super::swap::swap_in(mm, vma, page, e); }
    if let Some(pfn) = vma.pfn {
        let flags = vma.pte_flags() & !pt::PROTNONE | pt::PRESENT | if vma.flags & VM_WRITE != 0 { pt::WRITABLE } else { 0 };
        return install(mm, page, (pfn + (page - vma.start) / PAGE) * PAGE | flags);
    }
    if let Some(ops) = vma.ops.clone() {
        let fp = ops.fault(vma, page, acc.write)?;
        let mut flags = vma.pte_flags() & !pt::PROTNONE | pt::PRESENT;
        if vma.flags & VM_WRITE != 0 { flags |= pt::WRITABLE; }
        return match fp {
            FaultPage::Pfn(pfn) => install(mm, page, pfn * PAGE | flags | pt::SPECIAL),
            FaultPage::Retry => Ok(()),
            FaultPage::Page(pa) => {
                take_map_ref(pa.as_u64());
                install(mm, page, pa.as_u64() | flags).inspect_err(|_| drop_map_ref(pa.as_u64()))
            }
        };
    }
    if vma.mapping.is_some() { return file_fault(mm, vma, page, acc); }
    anon_fault(mm, vma, page)
}

/// A write to a present read-only entry in a writable VMA: copy on write (private), or
/// the first write to a shared page (`page_mkwrite`).
fn write_protect_fault(mm: &Mm, vma: &Vma, page: u64, e: u64) -> Result<(), FaultError> {
    if vma.is_shared() {
        if e & pt::SPECIAL != 0 || vma.mapping.is_none() {
            if let Some(r) = vma.ops.as_ref().and_then(|o| o.page_mkwrite(vma, page)) {
                if !r? { return Ok(()); }
            }
            return set_writable(mm, page);
        }
        return shared_mkwrite(mm, vma, page);
    }
    memory::with(|m| wp_private(m, mm.l4, page)).then_some(()).ok_or(FaultError::Oom)
}

fn handle_locked_retry(mm: &Mm, vma: &Vma, page: u64) -> Result<(), FaultError> {
    let e = memory::with(|m| pt::get(m, mm.l4, page));
    if e & pt::WRITABLE != 0 { return Ok(()); }
    write_protect_fault(mm, vma, page, e)
}

fn set_writable(mm: &Mm, page: u64) -> Result<(), FaultError> {
    memory::with(|m| {
        if let Some(e) = pt::entry(m, mm.l4, page, false) { *e = (*e | pt::WRITABLE) & !pt::COW; }
        pt::flush_page(mm.l4, page);
    });
    Ok(())
}

/// Give the writer of a private page its own writable copy: in place if the page is
/// anonymous and nobody else has it, else a copy. Returns false when out of memory.
pub fn wp_private(m: &mut memory::Memory, l4: PhysFrame, page: u64) -> bool {
    let Some(e) = pt::entry(m, l4, page, false) else { return false };
    let old = *e;
    if old & pt::SPECIAL != 0 {
        *e = (old | pt::WRITABLE) & !pt::COW;
    } else {
        let pa = pt::frame_of(old);
        let p = page::page(PhysAddr::new(pa));
        if p.test(PG_ANON) && p.count() == 1 {
            // Every other sharer already copied or exited: the frame is ours alone.
            p.clear(PG_COW);
            *e = (old | pt::WRITABLE) & !pt::COW;
        } else {
            let Some(new) = m.alloc_anon_frame() else { return false };
            unsafe {
                core::ptr::copy_nonoverlapping((memory::phys_offset() + pa) as *const u8,
                    (memory::phys_offset() + new.start_address().as_u64()) as *mut u8, 4096);
            }
            *e = (old & !(pt::ADDR | pt::COW | pt::SHARED | pt::DIRTY)) | new.start_address().as_u64() | pt::WRITABLE;
            m.release_frame(PhysFrame::containing_address(PhysAddr::new(pa)));
        }
    }
    pt::flush_page(l4, page);
    true
}

/// Install a new entry (the page wasn't mapped).
pub(crate) fn install(mm: &Mm, page: u64, entry: u64) -> Result<(), FaultError> {
    memory::with(|m| {
        let e = pt::entry(m, mm.l4, page, true).ok_or(FaultError::Oom)?;
        debug_assert!(!pt::is_mapped(*e));
        *e = entry;
        mm.rss.fetch_add(1, Ordering::Relaxed);
        pt::flush_page(mm.l4, page);
        Ok(())
    })
}

/// A mapping's reference to a frame with a `struct Page`.
pub(crate) fn take_map_ref(pa: u64) {
    page::get_page(PhysAddr::new(pa));
    page::page(PhysAddr::new(pa)).mapcount.fetch_add(1, Ordering::Relaxed);
}

fn drop_map_ref(pa: u64) {
    memory::with(|m| m.release_frame(PhysFrame::containing_address(PhysAddr::new(pa))));
}

fn anon_fault(mm: &Mm, vma: &Vma, page: u64) -> Result<(), FaultError> {
    let flags = vma.pte_flags() | if vma.flags & VM_WRITE != 0 { pt::WRITABLE } else { 0 };
    memory::with(|m| {
        let f = m.alloc_anon_frame().ok_or(FaultError::Oom)?;
        let Some(e) = pt::entry(m, mm.l4, page, true) else {
            m.release_frame(f);
            return Err(FaultError::Oom);
        };
        *e = f.start_address().as_u64() | flags;
        mm.rss.fetch_add(1, Ordering::Relaxed);
        pt::flush_page(mm.l4, page);
        Ok(())
    })
}

/// Size of the file behind a VMA (no end for anonymous shared memory).
fn file_size(vma: &Vma) -> u64 { vma.file.as_ref().map(|f| f.inode.size()).unwrap_or(u64::MAX) }

fn read_error(e: i64) -> FaultError { if e == ENOMEM { FaultError::Oom } else { FaultError::Bus(BUS_OBJERR) } }

/// A page of a file (or shared anonymous) mapping isn't mapped.
fn file_fault(mm: &Mm, vma: &Vma, page: u64, acc: Access) -> Result<(), FaultError> {
    let m = vma.mapping.as_ref().unwrap();
    let idx = vma.index_of(page);
    loop {
        if idx.saturating_mul(PAGE) >= page_up(file_size(vma)) { return Err(FaultError::Bus(BUS_ADRERR)); }
        let cached = m.find_get_page(idx).is_some_and(|p| p.page().test(crate::page::PG_UPTODATE));
        if !cached { MAJOR_FAULTS.fetch_add(1, Ordering::Relaxed); }
        let pg = m.read_page(idx, true).map_err(read_error)?;
        if vma.is_shared() && acc.write {
            return shared_write_new(mm, vma, page, &pg);
        }
        if !vma.is_shared() && acc.write {
            // Private write: straight to an anonymous copy.
            let flags = vma.pte_flags() | pt::WRITABLE;
            return memory::with(|mem| {
                let f = mem.alloc_anon_frame().ok_or(FaultError::Oom)?;
                unsafe { core::ptr::copy_nonoverlapping(pg.bytes().as_ptr(), (memory::phys_offset() + f.start_address().as_u64()) as *mut u8, 4096) };
                let Some(e) = pt::entry(mem, mm.l4, page, true) else { mem.release_frame(f); return Err(FaultError::Oom) };
                *e = f.start_address().as_u64() | flags;
                mm.rss.fetch_add(1, Ordering::Relaxed);
                pt::flush_page(mm.l4, page);
                Ok(())
            });
        }
        // Read: map the cache page itself, read-only. Lock it so truncate can't take it
        // out of the cache in between (truncate unmaps after removing pages).
        pg.page().lock();
        if !m.owns(&pg) { pg.page().unlock(); continue; }
        let r = map_cache_pages(mm, vma, page, &pg);
        pg.page().unlock();
        return r;
    }
}

/// Entry bits for a cache page mapped read-only into `vma`.
fn cache_ro_flags(vma: &Vma) -> u64 {
    let mut f = vma.pte_flags();
    if !vma.is_shared() && vma.flags & VM_WRITE != 0 { f |= pt::COW; }
    f
}

/// Map `pg` at `page` read-only, plus cached neighbours (fault-around).
fn map_cache_pages(mm: &Mm, vma: &Vma, page: u64, pg: &PageRef) -> Result<(), FaultError> {
    let m = vma.mapping.as_ref().unwrap();
    let flags = cache_ro_flags(vma);
    let size = file_size(vma);
    // Neighbours: within the VMA, an aligned window, only pages already uptodate.
    let lo = page_down(page / PAGE / FAULT_AROUND * FAULT_AROUND * PAGE).max(vma.start);
    let hi = (lo + FAULT_AROUND * PAGE).min(vma.end);
    let mut extra: Vec<(u64, PageRef)> = Vec::new();
    let mut va = lo;
    while va < hi {
        if va != page {
            let i = vma.index_of(va);
            if i.saturating_mul(PAGE) < size {
                if let Some(p) = m.find_get_page(i) {
                    let pp = p.page();
                    if pp.test(crate::page::PG_UPTODATE) && !pp.test(crate::page::PG_LOCKED) { extra.push((va, p)); }
                }
            }
        }
        va += PAGE;
    }
    memory::with(|mem| {
        let e = pt::entry(mem, mm.l4, page, true).ok_or(FaultError::Oom)?;
        take_map_ref(pg.phys().as_u64());
        *e = pg.phys().as_u64() | flags;
        mm.rss.fetch_add(1, Ordering::Relaxed);
        pt::flush_page(mm.l4, page);
        for (va, p) in &extra {
            // Truncate takes pages out under the tree lock and then unmaps, with the page
            // locked: a page still owned here is safe to map (it'd be unmapped after).
            if !m.owns(p) { continue; }
            let Some(e) = pt::entry(mem, mm.l4, *va, true) else { break };
            if *e != 0 { continue; } // mapped, or a swapped-out private copy
            take_map_ref(p.phys().as_u64());
            *e = p.phys().as_u64() | flags;
            mm.rss.fetch_add(1, Ordering::Relaxed);
            pt::flush_page(mm.l4, *va);
        }
        Ok(())
    })
}

/// Make page `idx` of a shared mapping writable: allocate its storage (within the file
/// size) and mark it dirty. With the page locked.
fn mkwrite(vma: &Vma, pg: &PageRef) -> Result<(), FaultError> {
    let m = vma.mapping.as_ref().unwrap();
    let pos = pg.index() * PAGE;
    let size = file_size(vma);
    if pos >= size { return Err(FaultError::Bus(BUS_ADRERR)); }
    let len = (size - pos).min(PAGE);
    if let Some(f) = &vma.file {
        f.inode.sb.check_writable().map_err(|_| FaultError::Bus(BUS_OBJERR))?;
    }
    let fresh = if vma.file.is_some() { m.ops.prepare_write(pos, len).map_err(|e| if e == ENOMEM { FaultError::Oom } else { FaultError::Bus(BUS_OBJERR) })? } else { 0 };
    m.set_dirty(pg, crate::page::sectors_for(0, len as usize) | fresh);
    if vma.file.is_some() { m.ops.write_end(pos, len); }
    if let Some(f) = &vma.file { f.inode.touch_mc(); }
    Ok(())
}

/// First write to a not-yet-mapped page of a shared mapping.
fn shared_write_new(mm: &Mm, vma: &Vma, page: u64, pg: &PageRef) -> Result<(), FaultError> {
    let m = vma.mapping.as_ref().unwrap();
    pg.page().lock();
    if !m.owns(pg) { pg.page().unlock(); return Err(FaultError::Bus(BUS_ADRERR)); }
    let r = mkwrite(vma, pg).and_then(|_| memory::with(|mem| {
        let e = pt::entry(mem, mm.l4, page, true).ok_or(FaultError::Oom)?;
        take_map_ref(pg.phys().as_u64());
        *e = pg.phys().as_u64() | vma.pte_flags() | pt::WRITABLE;
        mm.rss.fetch_add(1, Ordering::Relaxed);
        pt::flush_page(mm.l4, page);
        Ok(())
    }));
    pg.page().unlock();
    pagecache::balance_dirty(m);
    r
}

/// First write to a mapped read-only page of a shared mapping.
fn shared_mkwrite(mm: &Mm, vma: &Vma, page: u64) -> Result<(), FaultError> {
    let m = vma.mapping.as_ref().unwrap();
    let pa = memory::with(|mem| pt::get(mem, mm.l4, page));
    let pa = pt::frame_of(pa);
    let pg = unsafe { page::get_page(PhysAddr::new(pa)); PageRef::from_raw(PhysAddr::new(pa)) };
    pg.page().lock();
    if !m.owns(&pg) { pg.page().unlock(); return Err(FaultError::Bus(BUS_ADRERR)); }
    let r = mkwrite(vma, &pg).map(|_| memory::with(|mem| {
        if let Some(e) = pt::entry(mem, mm.l4, page, false) {
            if pt::frame_of(*e) == pa { *e |= pt::WRITABLE; }
        }
        pt::flush_page(mm.l4, page);
    }));
    pg.page().unlock();
    pagecache::balance_dirty(m);
    r
}

/// `addr` is below a stack VMA within its growth limit: extend the stack down to it.
fn grow_stack(vm: &mut VmState, addr: u64) -> Result<(), FaultError> {
    let err = FaultError::Segv(SEGV_MAPERR);
    let (&k, v) = vm.vmas.range(addr..).next().ok_or(err)?;
    if v.flags & VM_GROWSDOWN == 0 || v.end - page_down(addr) > STACK_LIMIT { return Err(err); }
    let new_start = page_down(addr);
    // Keep a guard page above whatever is below.
    if let Some((_, below)) = vm.vmas.range(..addr).next_back() {
        if below.end + PAGE > new_start { return Err(err); }
    }
    let mut v = vm.vmas.remove(&k).unwrap();
    v.start = new_start;
    vm.vmas.insert(new_start, v);
    Ok(())
}

/// Make `[start, end)` of the current address space accessible to the kernel (fault in
/// missing pages, break copy-on-write for writes). EFAULT if part of it can't be.
pub fn fault_in(start: u64, end: u64, write: bool) -> Result<(), i64> {
    if crate::sync::percpu::in_atomic() {
        crate::serial_println!("[mm] user access to {:#x} needs a fault, but the caller holds a spinlock", start);
        return Err(EFAULT);
    }
    let mm = current_mm().ok_or(EFAULT)?;
    let mut page = page_down(start);
    let mut retries = 0;
    while page < end {
        let e = memory::with(|m| pt::get(m, mm.l4, page));
        let ok = e & pt::PRESENT != 0 && e & pt::USER != 0 && (!write || e & pt::WRITABLE != 0);
        if !ok {
            handle(&mm, page, Access { write, ..Default::default() }).map_err(|_| EFAULT)?;
            // A driver's fault may ask for a retry (FaultPage::Retry): look again, for
            // a while (a GPU waking from a power-down takes milliseconds).
            let e = memory::with(|m| pt::get(m, mm.l4, page));
            if e & pt::PRESENT == 0 || (write && e & pt::WRITABLE == 0) {
                retries += 1;
                if retries > 100_000 { return Err(EFAULT); }
                crate::process::schedule();
                continue;
            }
        }
        retries = 0;
        page += PAGE;
    }
    Ok(())
}

/// Fault in `[start, end)` of `mm` (MAP_POPULATE, mlock, madvise WILLNEED-style).
/// Stops quietly at the first page that can't be. The range can be any size: it gives
/// up the CPU when asked to and stops with EINTR when the task is being killed.
pub fn populate(mm: &Mm, start: u64, end: u64, write: bool) -> Result<(), i64> {
    let mut page = page_down(start);
    let mut n = 0u32;
    while page < end {
        n = n.wrapping_add(1);
        if n % 16 == 0 {
            crate::process::cond_resched();
            if crate::process::fatal_signal_pending() { return Err(crate::syscall::errno::EINTR); }
        }
        let e = memory::with(|m| pt::get(m, mm.l4, page));
        if e & pt::PRESENT == 0 || (write && e & pt::WRITABLE == 0) {
            if handle(mm, page, Access { write, ..Default::default() }).is_err() { return Ok(()); }
        }
        page += PAGE;
    }
    Ok(())
}

/// Write `data` at `addr` of `mm` from the kernel (exec's loader: arguments, zeroing
/// bss), whatever the VMA's permissions say.
pub fn poke(mm: &Mm, mut addr: u64, mut data: &[u8]) -> Result<(), FaultError> {
    while !data.is_empty() {
        let page = page_down(addr);
        let n = ((page + PAGE - addr) as usize).min(data.len());
        let vma_writable = mm.vm.lock().find(page).map(|v| v.flags & VM_WRITE != 0).ok_or(FaultError::Segv(SEGV_MAPERR))?;
        let ok = |e: u64| e & pt::PRESENT != 0 && e & pt::WRITABLE != 0;
        if !ok(memory::with(|m| pt::get(m, mm.l4, page))) {
            handle(mm, page, Access { write: true, exec: false, force: true })?;
        }
        memory::with(|m| {
            if !ok(pt::get(m, mm.l4, page)) && !wp_private(m, mm.l4, page) { return Err(FaultError::Oom); }
            let e = pt::entry(m, mm.l4, page, false).unwrap();
            let pa = pt::frame_of(*e) + (addr - page);
            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), (memory::phys_offset() + pa) as *mut u8, n) };
            // A private copy now, but the VMA itself stays read-only.
            if !vma_writable { *e &= !pt::WRITABLE; pt::flush_page(mm.l4, page); }
            Ok(())
        })?;
        addr += n as u64;
        data = &data[n..];
    }
    Ok(())
}

/// A page fault in user mode at `addr`. Interrupts must be on.
pub fn user_fault(addr: u64, write: bool, exec: bool) -> Result<(), FaultError> {
    let Some(mm) = current_mm() else { return Err(FaultError::Segv(SEGV_MAPERR)) };
    handle(&mm, addr, Access { write, exec, force: false })
}
