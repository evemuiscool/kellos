//! Swap: private anonymous pages written out to a disk or a file when RAM runs short.
//!
//! ## Swap areas
//!
//! `swapon` adds an area: a block device or a regular file prepared by `mkswap` (Linux's
//! version-1 header: "SWAPSPACE2" at the end of page 0, the last usable page and a list
//! of bad pages). Page 0 is the header; every other page is a *slot*. A file's pages are
//! looked up on the disk once, at swapon (`InodeOps::bmap`): it must have no holes, and
//! each 4 KiB page must be contiguous on the disk. After that, swap I/O goes straight to
//! the block device, never through the page cache (reclaim must not need memory to free
//! memory), and the file refuses writes and truncation (ETXTBSY) until swapoff.
//! Areas are used highest priority first (`SWAP_FLAG_PREFER`, else -1, -2, ... in
//! swapon order).
//!
//! Every slot has a count: the page-table swap entries (pt.rs) that refer to it. fork
//! copies an entry (`dup`), unmapping and swap-in drop one (`free`); 0 is free.
//!
//! ## Swapping out
//!
//! There is no reverse map (frame -> PTEs), so reclaim walks page tables instead, like
//! Linux 2.4: `swap_out` goes round the address spaces from where it stopped last time,
//! looking at the private anonymous pages of each one whose VMA lock it can take
//! without waiting. A page referenced since the last visit (ACCESSED) gets a second
//! chance; an idle one that only this entry maps (refcount 1: not shared copy-on-write,
//! pinned or held by the kernel) gets a slot. Its entry becomes the swap entry and the
//! TLBs are flushed (under `MEMORY`), so from then on only we can see the frame; then
//! the page is written, still holding the VMA lock, and the frame is freed. (A write
//! error puts the page back.) Holding the VMA lock means no fault, fork, munmap or gup
//! of that address space can meet the half-done entry: they all take it.
//!
//! ## Swapping in
//!
//! A fault on a swap entry (`swap_in`, from fault.rs, VMA lock held) reads the slot into
//! a new frame, maps it (writable if the VMA is: the copy is private to this address
//! space even if a fork shares the slot) and drops the entry's count on the slot.
//!
//! ## Locking
//!
//! `AREAS` is a spinlock taken inside `MEMORY` (zap and fork free and copy entries
//! there) and allocates nothing while held. Swap I/O happens with neither held.
use super::*;
use crate::block::BlockDevice;
use crate::page::{self, PG_ANON, PG_LOCKED, PG_PAGECACHE};
use crate::sync::SpinLock;
use crate::vfs::{InodeRef, Path};
use core::sync::atomic::AtomicBool;

pub const MAX_SWAPFILES: usize = 8;
pub const SWAP_FLAG_PREFER: u64 = 0x8000;
pub const SWAP_FLAG_PRIO_MASK: u64 = 0x7fff;
pub const SWAP_FLAG_DISCARD: u64 = 0x10000;
const SWAP_FLAGS_VALID: u64 = SWAP_FLAG_PRIO_MASK | SWAP_FLAG_PREFER | SWAP_FLAG_DISCARD | 0x20000 | 0x40000;

/// Slot count of a slot that is never used (the header, bad pages).
const BAD: u32 = u32::MAX;
const SECTORS_PER_PAGE: u64 = PAGE / 512;

/// Where the pages of an area are on its device.
enum Backing {
    /// A whole block device: page `i` at sector `8 i`.
    Device,
    /// A file: the first sector of each page (all 8 sectors are contiguous).
    File(Vec<u64>),
}

struct Area {
    dev: Arc<BlockDevice>,
    backing: Backing,
    /// Count per slot (`BAD` for the header and bad pages).
    map: Vec<u32>,
    /// Usable slots (not BAD).
    pages: u64,
    /// Slots with a count.
    inuse: u64,
    /// Where the next search for a free slot starts.
    hint: u64,
    prio: i32,
    /// New slots may be handed out (false while swapoff empties it).
    writable: bool,
    /// What /proc/swaps shows.
    name: String,
    /// The device node or the file (kept open; also identifies the area for swapoff).
    inode: InodeRef,
}

impl Area {
    fn lba(&self, slot: u64) -> u64 {
        match &self.backing {
            Backing::Device => slot * SECTORS_PER_PAGE,
            Backing::File(l) => l[slot as usize],
        }
    }
    fn is_file(&self) -> bool { matches!(self.backing, Backing::File(_)) }
}

static AREAS: SpinLock<[Option<Area>; MAX_SWAPFILES]> = SpinLock::new([const { None }; MAX_SWAPFILES]);
/// Priority of the next area swapped on without SWAP_FLAG_PREFER.
static NEXT_PRIO: AtomicU64 = AtomicU64::new(1);
/// Serializes swapon/swapoff.
static SWAPON_LOCK: Mutex<()> = Mutex::new(());

pub static PSWPOUT: AtomicU64 = AtomicU64::new(0);
pub static PSWPIN: AtomicU64 = AtomicU64::new(0);
pub static SWAP_WRITE_ERRORS: AtomicU64 = AtomicU64::new(0);

fn with_areas<R>(f: impl FnOnce(&mut [Option<Area>; MAX_SWAPFILES]) -> R) -> R { f(&mut AREAS.lock()) }

// ---------------- slots ----------------

/// A free slot (count 1) from the highest-priority area that has one, as a swap entry.
fn alloc_slot() -> Option<u64> {
    with_areas(|areas| {
        let ty = (0..MAX_SWAPFILES)
            .filter(|&i| areas[i].as_ref().is_some_and(|a| a.writable && a.inuse < a.pages))
            .max_by_key(|&i| (areas[i].as_ref().unwrap().prio, core::cmp::Reverse(i)))?;
        let a = areas[ty].as_mut().unwrap();
        let n = a.map.len() as u64;
        let mut s = a.hint;
        for _ in 0..n {
            if s >= n { s = 1; }
            if a.map[s as usize] == 0 {
                a.map[s as usize] = 1;
                a.inuse += 1;
                a.hint = s + 1;
                return Some(pt::swp_entry(ty, s));
            }
            s += 1;
        }
        None
    })
}

/// One more swap entry refers to the slot of `e` (fork).
pub fn dup(e: u64) {
    let (ty, off) = pt::swp_decode(e);
    let ok = with_areas(|areas| match areas[ty].as_mut().and_then(|a| a.map.get_mut(off as usize)) {
        Some(c) if *c != 0 && *c != BAD => { *c += 1; true }
        _ => false,
    });
    if !ok { crate::serial_println!("[swap] dup of a bad swap entry {:#x}", e); }
}

/// A swap entry referring to the slot of `e` went away.
pub fn free(e: u64) {
    let (ty, off) = pt::swp_decode(e);
    let ok = with_areas(|areas| {
        let Some(a) = areas[ty].as_mut() else { return false };
        match a.map.get_mut(off as usize) {
            Some(c) if *c != 0 && *c != BAD => {
                *c -= 1;
                if *c == 0 { a.inuse -= 1; }
                true
            }
            _ => false,
        }
    });
    if !ok { crate::serial_println!("[swap] free of a bad swap entry {:#x}", e); }
}

/// The device and first sector of the slot of `e`.
fn locate(e: u64) -> Option<(Arc<BlockDevice>, u64)> {
    let (ty, off) = pt::swp_decode(e);
    with_areas(|areas| {
        let a = areas[ty].as_ref()?;
        let c = *a.map.get(off as usize)?;
        (c != 0 && c != BAD).then(|| (a.dev.clone(), a.lba(off)))
    })
}

fn frame_bytes(pa: u64) -> &'static mut [u8] {
    unsafe { core::slice::from_raw_parts_mut((memory::phys_offset() + pa) as *mut u8, PAGE as usize) }
}

/// Is `dev` a swap partition now? (Its device file refuses writes.)
pub fn is_swap_device(dev: &Arc<BlockDevice>) -> bool {
    with_areas(|areas| areas.iter().flatten().any(|a| !a.is_file() && Arc::ptr_eq(&a.dev, dev)))
}

/// (total, free) slots in all areas.
pub fn totals() -> (u64, u64) {
    with_areas(|areas| areas.iter().flatten().fold((0, 0), |(t, f), a| (t + a.pages, f + (a.pages - a.inuse))))
}

/// /proc/swaps.
pub fn proc_swaps() -> Vec<u8> {
    use core::fmt::Write;
    let mut out = String::from("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n");
    with_areas(|areas| {
        for a in areas.iter().flatten() {
            let _ = writeln!(out, "{:<40}{}\t{}\t\t{}\t\t{}", a.name, if a.is_file() { "file\t" } else { "partition" },
                a.pages * 4, a.inuse * 4, a.prio);
        }
    });
    out.into_bytes()
}

// ---------------- swapping in ----------------

/// Pages read or written in one I/O at most: a run of slots contiguous on the disk.
const CLUSTER: usize = 16;

/// A buffer for clustered I/O (None if the heap can't spare one: then page by page).
fn bounce() -> Option<Vec<u8>> {
    let mut v: Vec<u8> = Vec::new();
    v.try_reserve_exact(CLUSTER * PAGE as usize).ok()?;
    v.resize(CLUSTER * PAGE as usize, 0);
    Some(v)
}

/// Is the slot of `e` exactly `n` pages after `lba` on `dev` (and in use)?
fn follows(e: u64, dev: &Arc<BlockDevice>, lba: u64, n: u64) -> bool {
    locate(e).is_some_and(|(d, l)| Arc::ptr_eq(&d, dev) && l == lba + n * SECTORS_PER_PAGE)
}

/// A fault on swap entry `e` at `page` of `vma` (the VMA lock held): read the page back,
/// and with it (in the same I/O) the pages after it in the VMA whose entries are the
/// slots after its own: pages swapped out together tend to be needed together.
pub fn swap_in(mm: &Mm, vma: &Vma, page: u64, e: u64) -> Result<(), FaultError> {
    let (dev, lba) = locate(e).ok_or(FaultError::Bus(BUS_OBJERR))?;
    let mut run = [(0u64, 0u64, 0u64); CLUSTER]; // (address, swap entry, frame)
    run[0] = (page, e, 0);
    let mut n = 1;
    let (ty, off) = pt::swp_decode(e);
    if crate::frame::free_frames() > pagecache::low_watermark() + CLUSTER as u64 {
        memory::with(|m| {
            while n < CLUSTER {
                let va = page + n as u64 * PAGE;
                if va >= vma.end { break; }
                let ei = pt::get(m, mm.l4, va);
                if !pt::is_swap(ei) || pt::swp_decode(ei) != (ty, off + n as u64) { break; }
                run[n] = (va, ei, 0);
                n += 1;
            }
        });
        n = (1..n).find(|&i| !follows(run[i].1, &dev, lba, i as u64)).unwrap_or(n);
    }
    for i in 0..n {
        let f = crate::frame::alloc_frame().or_else(|| {
            if i > 0 { return None; }
            pagecache::reclaim(32);
            crate::frame::alloc_frame()
        });
        match f {
            Some(f) => run[i].2 = f.as_u64(),
            None if i == 0 => return Err(FaultError::Oom),
            None => { n = i; break; }
        }
    }
    let free_frames = |run: &[(u64, u64, u64)]| for r in run { crate::frame::free_frame(PhysAddr::new(r.2)); };
    let mut buf = if n > 1 { bounce() } else { None };
    if buf.is_none() { free_frames(&run[1..n]); n = 1; }
    let r = match &mut buf {
        Some(b) => dev.read(lba, &mut b[..n * PAGE as usize]).map(|_| {
            for i in 0..n { frame_bytes(run[i].2).copy_from_slice(&b[i * PAGE as usize..(i + 1) * PAGE as usize]); }
        }),
        None => dev.read(lba, frame_bytes(run[0].2)),
    };
    drop(buf);
    if let Err(err) = r {
        crate::serial_println!("[swap] read of slot {:#x} (+{}) failed: {}", e, n - 1, err);
        free_frames(&run[..n]);
        return Err(FaultError::Bus(BUS_OBJERR));
    }
    PSWPIN.fetch_add(n as u64, Ordering::Relaxed);
    fault::MAJOR_FAULTS.fetch_add(1, Ordering::Relaxed);
    let flags = vma.pte_flags() | if vma.flags & VM_WRITE != 0 { pt::WRITABLE } else { 0 };
    memory::with(|m| {
        for (i, &(va, ent, pa)) in run[..n].iter().enumerate() {
            let p = page::page(PhysAddr::new(pa));
            p.set(PG_ANON);
            p.mapcount.store(1, Ordering::Relaxed);
            match pt::entry(m, mm.l4, va, false) {
                Some(en) if *en == ent => {
                    // Read-ahead pages start unreferenced: first to go again if unused.
                    *en = pa | flags | if i == 0 { pt::ACCESSED } else { 0 };
                    mm.rss.fetch_add(1, Ordering::Relaxed);
                    free(ent);
                }
                // Can't happen while the VMA lock is held; don't lose the frame if it does.
                _ => m.release_frame(PhysFrame::containing_address(PhysAddr::new(pa))),
            }
        }
        pt::flush_page(mm.l4, page);
    });
    Ok(())
}

// ---------------- swapping out ----------------

/// Where `swap_out` goes on next time: (pid, address).
static CURSOR: SpinLock<(u64, u64)> = SpinLock::new((0, 0));
static SCANNING: AtomicBool = AtomicBool::new(false);
/// Pages written per scan batch at most (one 2 MiB stretch of page table).
const BATCH: usize = 512;

/// Is `v` a VMA whose pages may be swapped?
fn swappable(v: &Vma) -> bool {
    !v.is_shared() && v.ops.is_none() && v.pfn.is_none() && v.flags & (VM_LOCKED | VM_IO | VM_PFNMAP) == 0
}

/// Are there free slots anywhere?
pub fn available() -> bool { let (t, f) = totals(); t > 0 && f > 0 }

/// Swap out up to `want` pages. Must be able to sleep. Returns the frames freed.
pub fn swap_out(want: usize) -> usize {
    if want == 0 || !available() || !crate::process::can_sleep() { return 0; }
    if SCANNING.swap(true, Ordering::AcqRel) { return 0; }
    let mut procs: Vec<(u64, MmRef)> = crate::process::with_sched(|s| {
        s.procs.iter().filter_map(|(&pid, p)| p.space.clone().map(|m| (pid as u64, m))).collect()
    });
    // Threads share an address space: visit it once (as its lowest pid).
    let mut seen: Vec<*const Mm> = Vec::new();
    procs.retain(|(_, m)| { let p = Arc::as_ptr(m); if seen.contains(&p) { false } else { seen.push(p); true } });
    drop(seen);
    let (cpid, cva) = *CURSOR.lock();
    let first = procs.iter().position(|(pid, _)| *pid >= cpid).unwrap_or(0);
    // Up to every PTE twice: once to clear ACCESSED bits, once to swap.
    let mut budget: u64 = procs.iter().map(|(_, m)| m.rss.load(Ordering::Relaxed)).sum::<u64>() * 2 + 1024;
    let mut freed = 0;
    let n = procs.len();
    if n == 0 { SCANNING.store(false, Ordering::Release); return 0; }
    let mut stop = None;
    // Around twice: the first visit of a page may only clear its ACCESSED bit.
    'outer: for k in 0..2 * n + 1 {
        let (pid, mm) = &procs[(first + k) % n];
        let from = if k == 0 && *pid == cpid { cva } else { 0 };
        let Some(vm) = mm.vm.try_lock() else { continue };
        let r = scan_mm(mm, &vm, from, want - freed, &mut budget);
        drop(vm);
        freed += r.0;
        if let Some(va) = r.1 { stop = Some((*pid, va)); break 'outer; }
        if freed >= want || budget == 0 { stop = Some(((pid + 1), 0)); break; }
    }
    if let Some(c) = stop { *CURSOR.lock() = c; }
    SCANNING.store(false, Ordering::Release);
    freed
}

/// Scan `mm` from address `from`: swap out up to `want` idle private anonymous pages.
/// Returns (pages freed, where it stopped if it stopped before the end).
fn scan_mm(mm: &Mm, vm: &VmState, from: u64, want: usize, budget: &mut u64) -> (usize, Option<u64>) {
    let mut freed = 0;
    let mut victims: Vec<(u64, u64, u64)> = Vec::new();
    if victims.try_reserve(BATCH).is_err() { return (0, Some(from)); }
    for v in vm.vmas.values() {
        if v.end <= from || !swappable(v) { continue; }
        let mut va = v.start.max(from);
        while va < v.end {
            if freed >= want || *budget == 0 { return (freed, Some(va)); }
            let chunk_end = v.end.min((va | 0x1F_FFFF) + 1);
            victims.clear();
            let limit = (want - freed).min(BATCH);
            memory::with(|m| {
                pt::for_each_mapped(m, mm.l4, va, chunk_end, |pva, e| {
                    *budget = budget.saturating_sub(1);
                    if victims.len() >= limit { return; }
                    let old = *e;
                    if old & pt::PRESENT == 0 || old & (pt::SPECIAL | pt::SHARED) != 0 { return; }
                    let p = page::page(PhysAddr::new(pt::frame_of(old)));
                    if !p.test(PG_ANON) || p.flags() & (PG_PAGECACHE | PG_LOCKED) != 0 || p.count() != 1
                        || p.mapcount.load(Ordering::Relaxed) != 1 || p.pincount.load(Ordering::Relaxed) != 0 {
                        return;
                    }
                    if old & pt::ACCESSED != 0 {
                        // Used since we last looked: a second chance. (No TLB flush: at
                        // worst a busy page looks idle next time and comes back in.)
                        pt::clear_bits(e, pt::ACCESSED);
                        return;
                    }
                    let Some(ent) = alloc_slot() else { return };
                    // From here on the MMU can't reach the frame (once the TLBs are
                    // flushed below): its contents are final.
                    let old = unsafe { (*(e as *mut u64 as *const AtomicU64)).swap(ent, Ordering::AcqRel) };
                    victims.push((pva, old, ent));
                });
                if !victims.is_empty() { crate::tlb::flush_user(mm.l4, va, (chunk_end - va) / PAGE); }
            });
            if !victims.is_empty() {
                let (n, failed) = write_out(mm, &victims);
                freed += n;
                if failed { return (freed, Some(chunk_end)); }
            }
            va = chunk_end;
        }
    }
    (freed, None)
}

/// Write the pages of `victims` (address, old entry, swap entry) to their slots, runs
/// of slots contiguous on the disk in one I/O; free the frames written, put the others
/// back. Returns (frames freed, a write failed).
fn write_out(mm: &Mm, victims: &[(u64, u64, u64)]) -> (usize, bool) {
    debug_assert!(victims.len() <= BATCH);
    let mut ok = [false; BATCH];
    let mut failed = false;
    let mut buf = bounce();
    let mut i = 0;
    while i < victims.len() && !failed {
        let Some((dev, lba)) = locate(victims[i].2) else { failed = true; break };
        let mut n = 1;
        if buf.is_some() {
            while i + n < victims.len() && n < CLUSTER && follows(victims[i + n].2, &dev, lba, n as u64) { n += 1; }
        }
        let r = match &mut buf {
            Some(b) if n > 1 => {
                for k in 0..n {
                    b[k * PAGE as usize..(k + 1) * PAGE as usize].copy_from_slice(frame_bytes(pt::frame_of(victims[i + k].1)));
                }
                dev.write(lba, &b[..n * PAGE as usize])
            }
            _ => dev.write(lba, frame_bytes(pt::frame_of(victims[i].1))),
        };
        match r {
            Ok(()) => ok[i..i + n].fill(true),
            Err(err) => {
                crate::serial_println!("[swap] write of slot {:#x} (+{}) failed: {}", victims[i].2, n - 1, err);
                SWAP_WRITE_ERRORS.fetch_add(1, Ordering::Relaxed);
                failed = true;
            }
        }
        i += n;
    }
    drop(buf);
    let mut freed = 0;
    memory::with(|m| {
        for (&(va, old, ent), &done) in victims.iter().zip(&ok) {
            let Some(e) = pt::entry(m, mm.l4, va, false) else { continue };
            debug_assert_eq!(*e, ent);
            if done {
                m.release_frame(PhysFrame::containing_address(PhysAddr::new(pt::frame_of(old))));
                mm.rss.fetch_sub(1, Ordering::Relaxed);
                freed += 1;
            } else {
                *e = old;
                free(ent);
            }
        }
    });
    PSWPOUT.fetch_add(freed as u64, Ordering::Relaxed);
    (freed, failed)
}

// ---------------- swapon / swapoff ----------------

fn rd32(b: &[u8], o: usize) -> u32 { u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) }

/// Sector of a swap-file page that can't be used (not contiguous on the disk).
const NO_LBA: u64 = u64::MAX;

/// The device and per-page first sectors of a swap file. Holes are refused; pages
/// whose blocks are not contiguous on the disk are left out (`NO_LBA`), as Linux does.
fn map_file(inode: &InodeRef, pages: u64) -> Result<(Arc<BlockDevice>, Vec<u64>), i64> {
    let bs = inode.sb.block_size.max(512) as u64;
    if bs > PAGE || PAGE % bs != 0 { return Err(EINVAL); }
    let bpp = PAGE / bs;
    let mut lbas: Vec<u64> = Vec::new();
    lbas.try_reserve_exact(pages as usize).map_err(|_| ENOMEM)?;
    let mut dev: Option<Arc<BlockDevice>> = None;
    let mut skipped = 0;
    for p in 0..pages {
        let mut first = 0;
        let mut usable = true;
        for k in 0..bpp {
            let (d, lba) = inode.ops.bmap(inode, p * bpp + k)?.ok_or_else(|| {
                crate::serial_println!("[swap] swap file has holes (page {})", p);
                EINVAL
            })?;
            match &dev {
                None => dev = Some(d),
                Some(x) if Arc::ptr_eq(x, &d) => {}
                Some(_) => return Err(EINVAL),
            }
            if k == 0 { first = lba; } else if lba != first + k * (bs / 512) { usable = false; }
        }
        if !usable { skipped += 1; }
        lbas.push(if usable { first } else { NO_LBA });
    }
    if skipped > 0 { crate::serial_println!("[swap] {} pages of the swap file are not contiguous on disk: not used", skipped); }
    Ok((dev.ok_or(EINVAL)?, lbas))
}

/// swapon(2) of `path`.
pub fn swapon(path: &Path, flags: u64) -> Result<(), i64> {
    if flags & !SWAP_FLAGS_VALID != 0 { return Err(EINVAL); }
    let _g = SWAPON_LOCK.lock();
    let inode = path.inode();
    let mode = inode.mode();
    let ident = |a: &Area| Arc::ptr_eq(&a.inode, &inode);
    if with_areas(|areas| areas.iter().flatten().any(ident)) { return Err(EBUSY); }
    let (dev, backing, size_pages) = if mode & crate::vfs::S_IFMT == crate::vfs::S_IFBLK {
        let dev = crate::vfs::bdev::device(inode.meta.lock().rdev).ok_or(ENXIO)?;
        let devno = crate::vfs::bdev::devno_of(&dev);
        if crate::vfs::mount::mounts().iter().any(|m| m.sb.dev == devno) { return Err(EBUSY); }
        if with_areas(|areas| areas.iter().flatten().any(|a| Arc::ptr_eq(&a.dev, &dev) && !a.is_file())) { return Err(EBUSY); }
        // mkswap wrote through the buffer cache: to the disk with it, before we read
        // the header from the disk and start writing slots behind the cache's back.
        crate::vfs::bdev::get(&dev).sync()?;
        let pages = dev.sectors() / SECTORS_PER_PAGE;
        (dev, Backing::Device, pages)
    } else if crate::vfs::is_reg(mode) {
        inode.sb.check_writable()?;
        if inode.swapfile.load(Ordering::Acquire) { return Err(EBUSY); }
        // What mkswap (or dd) wrote must be on the disk, and stay there: the page cache
        // must not write a stale copy over swapped pages later.
        if let Some(m) = &inode.mapping { m.writeback()?; }
        let pages = inode.size() / PAGE;
        if pages < 2 { return Err(EINVAL); }
        let (dev, lbas) = map_file(&inode, pages)?;
        (dev, Backing::File(lbas), pages)
    } else {
        return Err(EINVAL);
    };
    if size_pages < 2 { return Err(EINVAL); }
    // The header.
    let lba0 = match &backing { Backing::Device => 0, Backing::File(l) => l[0] };
    if lba0 == NO_LBA { return Err(EINVAL); }
    let mut hdr = alloc::vec![0u8; PAGE as usize];
    dev.read(lba0, &mut hdr).map_err(|_| EIO)?;
    if &hdr[4086..4096] != b"SWAPSPACE2" {
        crate::serial_println!("[swap] {}: no swap signature (run mkswap)", crate::vfs::mount::d_path(path, &crate::vfs::current_root()));
        return Err(EINVAL);
    }
    if rd32(&hdr, 1024) != 1 { return Err(EINVAL); }
    let last = rd32(&hdr, 1028) as u64;
    let nbad = (rd32(&hdr, 1032) as usize).min((4086 - 1536) / 4);
    let slots = (last + 1).min(size_pages).min(1 << 40);
    if slots < 2 { return Err(EINVAL); }
    let mut map: Vec<u32> = Vec::new();
    map.try_reserve_exact(slots as usize).map_err(|_| ENOMEM)?;
    map.resize(slots as usize, 0);
    map[0] = BAD;
    if let Backing::File(l) = &backing {
        for (i, c) in map.iter_mut().enumerate() { if l[i] == NO_LBA { *c = BAD; } }
    }
    for i in 0..nbad {
        let b = rd32(&hdr, 1536 + 4 * i) as usize;
        if b > 0 && b < map.len() { map[b] = BAD; }
    }
    let pages = map.iter().filter(|&&c| c == 0).count() as u64;
    // Writable? (Read-only disks, a USB stick outside its write windows.) Writing the
    // header back changes nothing on the disk.
    if dev.write(lba0, &hdr).is_err() { return Err(EROFS); }
    let prio = if flags & SWAP_FLAG_PREFER != 0 { (flags & SWAP_FLAG_PRIO_MASK) as i32 }
               else { -(NEXT_PRIO.fetch_add(1, Ordering::Relaxed) as i32) };
    let name = crate::vfs::mount::d_path(path, &crate::vfs::current_root());
    let is_file = matches!(backing, Backing::File(_));
    let area = Area { dev, backing, map, pages, inuse: 0, hint: 1, prio, writable: true, name: name.clone(), inode: inode.clone() };
    let r = with_areas(|areas| match areas.iter().position(|a| a.is_none()) {
        Some(i) => { areas[i] = Some(area); Ok(()) }
        None => Err(area),
    });
    if let Err(area) = r { drop(area); return Err(EPERM); }
    if is_file { inode.swapfile.store(true, Ordering::Release); }
    crate::serial_println!("[swap] swapon {}: {} KiB, priority {}", name, pages * 4, prio);
    Ok(())
}

/// swapoff(2) of `path`: read every page of its area back in, then remove it.
pub fn swapoff(path: &Path) -> Result<(), i64> {
    let _g = SWAPON_LOCK.lock();
    let inode = path.inode();
    let ty = with_areas(|areas| {
        let i = areas.iter().position(|a| a.as_ref().is_some_and(|a| Arc::ptr_eq(&a.inode, &inode)))?;
        areas[i].as_mut().unwrap().writable = false;
        Some(i)
    }).ok_or(EINVAL)?;
    let r = drain(ty);
    let area = with_areas(|areas| {
        if r.is_ok() && areas[ty].as_ref().is_some_and(|a| a.inuse == 0) { areas[ty].take() }
        else { if let Some(a) = areas[ty].as_mut() { a.writable = true; } None }
    });
    let Some(area) = area else { return Err(r.err().unwrap_or(EBUSY)); };
    if area.is_file() { area.inode.swapfile.store(false, Ordering::Release); }
    crate::serial_println!("[swap] swapoff {}", area.name);
    drop(area);
    Ok(())
}

fn inuse(ty: usize) -> u64 { with_areas(|areas| areas[ty].as_ref().map_or(0, |a| a.inuse)) }

/// Swap in every page of area `ty`, in every address space. An address space's VMA
/// lock is held for a batch at a time, so reclaim can swap its other pages out (to
/// other areas) in between.
fn drain(ty: usize) -> Result<(), i64> {
    const DRAIN_BATCH: usize = 64;
    for _pass in 0..8 {
        if inuse(ty) == 0 { return Ok(()); }
        for mm in all_mms() {
            let mut resume = 0;
            loop {
                pagecache::ensure_free(DRAIN_BATCH as u64);
                let vm = mm.vm.lock();
                let mut batch: Vec<u64> = Vec::new();
                for v in vm.overlapping(resume, USER_END) {
                    memory::with(|m| pt::for_each_entry(m, mm.l4, v.start.max(resume), v.end, |va, e| {
                        if batch.len() < DRAIN_BATCH && pt::is_swap(*e) && pt::swp_decode(*e).0 == ty { batch.push(va); }
                    }));
                    if batch.len() >= DRAIN_BATCH { break; }
                }
                let Some(&last) = batch.last() else { break };
                for va in batch {
                    let e = memory::with(|m| pt::get(m, mm.l4, va));
                    if !pt::is_swap(e) || pt::swp_decode(e).0 != ty { continue; }
                    let Some(v) = vm.find(va) else { continue };
                    swap_in(&mm, v, va, e).map_err(|err| match err { FaultError::Oom => ENOMEM, _ => EIO })?;
                }
                drop(vm);
                resume = last + PAGE;
                if crate::process::signal_pending() { return Err(EINTR); }
            }
        }
    }
    if inuse(ty) == 0 { Ok(()) } else { Err(EBUSY) }
}
