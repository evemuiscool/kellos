//! The page cache.
//!
//! Every regular file's inode (and every block device used by a filesystem: the buffer
//! cache, see bdev.rs) has an `AddressSpace`: page index -> physical frame. The frames'
//! `page::Page` metadata records the owner (`mapping`, `index`) and state (`PG_UPTODATE`,
//! `PG_DIRTY` + which sectors, `PG_LOCKED` while I/O runs, `PG_LRU`).
//!
//! - Reads look pages up, reading missing ones through `AddressSpaceOps::readpages`
//!   with sequential readahead (a window that doubles up to `RA_MAX` pages while
//!   accesses stay sequential).
//! - Writes copy into pages and mark them dirty; `prepare_write` lets the filesystem
//!   allocate blocks first (so ENOSPC is reported by write(), not lost in writeback).
//! - Dirty pages are written back by the `flush` kernel thread (every
//!   `WRITEBACK_INTERVAL_MS`, or sooner when dirty memory passes `DIRTY_BACKGROUND`), by
//!   writers themselves above `DIRTY_LIMIT`, and by fsync/sync/syncfs/umount/shutdown.
//! - Memory pressure: page-cache allocations keep `low_watermark()` frames free by
//!   reclaiming clean, unmapped, unpinned pages from the cold end of a global LRU
//!   (second chance via `PG_REFERENCED`), then writing back dirty ones, then running the
//!   shrinkers (the dentry cache). `ensure_free` does the same before large anonymous
//!   allocations (mmap, brk, fork, exec), which must not sleep once they hold `MEMORY`.
//!
//! Lookups return a `PageRef`: the frame with one reference held, dropped by `Drop`.
//! That is what lets 4c map cached pages into user space (a mapping is one more
//! reference), and `page::pin_page` keeps a page from being reclaimed.
//!
//! Locks (see sync/mod.rs): the LRU lock comes before an address space's page-tree lock
//! (reclaim walks the LRU and removes pages from their trees); both are SpinLockNoIrq.
//! Page locks (`PG_LOCKED`, sleeping) come before the filesystem's locks: readpage and
//! writepage run with the page locked and take the filesystem lock inside.
use super::{InodeRef, Result, SuperBlock};
use crate::page::{self, Page, PG_DIRTY, PG_LOCKED, PG_LRU, PG_PAGECACHE, PG_REFERENCED, PG_UPTODATE};
use crate::sync::{Mutex, SpinLockNoIrq, WaitQueue};
use crate::syscall::errno::*;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use x86_64::PhysAddr;

pub const PAGE: usize = 4096;
/// Largest readahead window (pages).
pub const RA_MAX: u64 = 32;
pub const WRITEBACK_INTERVAL_MS: u64 = 5000;

/// How a filesystem moves pages between the cache and its storage.
#[allow(unused_variables)]
pub trait AddressSpaceOps: Send + Sync {
    /// Fill `bufs[i]` (one page each) with pages `start + i`. Unmapped parts (holes,
    /// beyond the end) read as zeros.
    fn readpages(&self, start: u64, bufs: &mut [&mut [u8]]) -> Result<()>;
    /// Write the dirty sectors (`masks[i]`, bit k = bytes 512k..512(k+1)) of pages
    /// `start + i` back to storage.
    fn writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> { Ok(()) }
    /// `writepages` for reclaim, which runs wherever a frame is needed: the caller may be
    /// inside `readpages` or `prepare_write` of this very file, or of another one that
    /// the holder of this file's lock is waiting for. So a filesystem whose `writepages`
    /// takes a lock that it also allocates under must only try it here: EAGAIN if it is
    /// taken (the pages stay dirty).
    fn try_writepages(&self, start: u64, bufs: &[&[u8]], masks: &[u8]) -> Result<()> { self.writepages(start, bufs, masks) }
    /// About to write bytes [pos, pos+len) (within one page, which is locked and valid):
    /// allocate storage for them. Returns the sectors of that page whose storage was
    /// just allocated: they are written back whole (the page holds zeros or data
    /// there), so no stale disk contents survive in a new block.
    fn prepare_write(&self, pos: u64, len: u64) -> Result<u8> { Ok(0) }
    /// After a successful `prepare_write`: the bytes are in the page and it is marked
    /// dirty (page still locked). A journalling filesystem ends the transaction handle
    /// `prepare_write` opened here, so the new blocks and the file size commit together.
    fn write_end(&self, pos: u64, len: u64) {}
    /// Clean pages can be dropped and read again; dirty ones can be written back. False
    /// for memory-only files (tmpfs): their pages are the data.
    fn backed(&self) -> bool { true }
}

pub struct AddressSpace {
    pub ops: Box<dyn AddressSpaceOps>,
    /// Superblock the pages belong to (for syncfs/umount), as a pointer identity.
    sb: usize,
    pages: SpinLockNoIrq<BTreeMap<u64, PhysAddr>>,
    dirty: SpinLockNoIrq<BTreeSet<u64>>,
    /// Readahead: the page after the last read, and the current window.
    ra_next: AtomicU64,
    ra_window: AtomicU64,
    /// Held while writing back (one writer of this mapping at a time).
    wb_lock: Mutex<()>,
    registered: AtomicBool,
    me: SpinLockNoIrq<Weak<AddressSpace>>,
}

static CACHED: AtomicU64 = AtomicU64::new(0);
static DIRTY_PAGES: AtomicU64 = AtomicU64::new(0);
/// Mappings with dirty pages, for the flusher and sync.
static DIRTY_MAPPINGS: SpinLockNoIrq<BTreeMap<usize, Weak<AddressSpace>>> = SpinLockNoIrq::new(BTreeMap::new());

pub fn cached_pages() -> u64 { CACHED.load(Ordering::Relaxed) }
pub fn dirty_pages() -> u64 { DIRTY_PAGES.load(Ordering::Relaxed) }

/// A cached page with a reference held (dropped with the `PageRef`).
pub struct PageRef(&'static Page);

impl PageRef {
    /// Wrap a reference the caller already holds on the frame at `pa` (it is dropped
    /// with the `PageRef`).
    ///
    /// # Safety
    /// The caller must own one reference to that frame.
    pub unsafe fn from_raw(pa: PhysAddr) -> PageRef { PageRef(page::page(pa)) }
    pub fn page(&self) -> &'static Page { self.0 }
    pub fn phys(&self) -> PhysAddr { self.0.phys() }
    pub fn bytes(&self) -> &'static mut [u8] { unsafe { core::slice::from_raw_parts_mut(self.0.data(), PAGE) } }
    pub fn index(&self) -> u64 { self.0.index.load(Ordering::Relaxed) }
}

impl Clone for PageRef {
    fn clone(&self) -> Self { page::get_page(self.0.phys()); PageRef(self.0) }
}

impl Drop for PageRef {
    fn drop(&mut self) { page::put_page(self.0.phys()); }
}

impl AddressSpace {
    pub fn new(sb: &SuperBlock, ops: Box<dyn AddressSpaceOps>) -> Arc<AddressSpace> {
        Self::new_raw(sb as *const SuperBlock as usize, ops)
    }

    /// An address space not tied to a superblock (a block device's).
    pub fn new_raw(sb: usize, ops: Box<dyn AddressSpaceOps>) -> Arc<AddressSpace> {
        let a = Arc::new(AddressSpace {
            ops, sb, pages: SpinLockNoIrq::new(BTreeMap::new()), dirty: SpinLockNoIrq::new(BTreeSet::new()),
            ra_next: AtomicU64::new(0), ra_window: AtomicU64::new(0), wb_lock: Mutex::new(()),
            registered: AtomicBool::new(false), me: SpinLockNoIrq::new(Weak::new()),
        });
        *a.me.lock() = Arc::downgrade(&a);
        a
    }

    fn id(&self) -> usize { self as *const AddressSpace as usize }

    /// Is `p` (still) a page of this mapping? (False once truncated or reclaimed.)
    pub fn owns(&self, p: &PageRef) -> bool { p.page().mapping.load(Ordering::Acquire) == self.id() }

    pub fn nrpages(&self) -> usize { self.pages.lock().len() }
    pub fn ndirty(&self) -> usize { self.dirty.lock().len() }

    /// The cached page `index`, with a reference (uptodate or not).
    pub fn find_get_page(&self, index: u64) -> Option<PageRef> {
        let p = self.pages.lock().get(&index).map(|&pa| { page::get_page(pa); page::page(pa) })?;
        p.set(PG_REFERENCED);
        Some(PageRef(p))
    }

    /// Allocate a frame for the cache and insert it locked and not uptodate at `index`,
    /// unless a page is already there (then that one, unlocked, and false).
    fn add_locked(&self, index: u64) -> Result<(PageRef, bool)> {
        let frame = alloc_cache_frame()?;
        let p = page::page(frame);
        let mut tree = self.pages.lock();
        if let Some(&pa) = tree.get(&index) {
            drop(tree);
            page::put_page(frame);
            page::get_page(pa);
            return Ok((PageRef(page::page(pa)), false));
        }
        p.set(PG_PAGECACHE | PG_LOCKED);
        p.mapping.store(self.id(), Ordering::Release);
        p.index.store(index, Ordering::Release);
        tree.insert(index, frame);
        drop(tree);
        page::get_page(frame); // the cache's reference + the caller's
        CACHED.fetch_add(1, Ordering::Relaxed);
        if self.ops.backed() { lru_add(p); }
        Ok((PageRef(p), true))
    }

    /// Page `index` with valid contents (read from storage if needed, with readahead
    /// when `ra` and accesses are sequential).
    pub fn read_page(&self, index: u64, ra: bool) -> Result<PageRef> {
        if let Some(p) = self.find_get_page(index) {
            if p.page().test(PG_UPTODATE) { self.ra_hit(index); return Ok(p); }
            p.page().lock();
            let r = if p.page().test(PG_UPTODATE) { Ok(()) } else { self.fill(&[&p]) };
            p.page().unlock();
            return r.map(|_| p);
        }
        // Missing: this page plus a readahead window of following missing pages.
        let window = if ra { self.ra_window_for(index) } else { 1 };
        let (first, new) = self.add_locked(index)?;
        if !new {
            first.page().wait_unlocked();
            if first.page().test(PG_UPTODATE) { return Ok(first); }
            return self.read_page(index, false);
        }
        let mut batch: Vec<PageRef> = alloc::vec![first];
        for i in index + 1..index + window {
            if self.pages.lock().contains_key(&i) { break; }
            match self.add_locked(i) {
                Ok((p, true)) => batch.push(p),
                _ => break,
            }
        }
        let refs: Vec<&PageRef> = batch.iter().collect();
        let r = self.fill(&refs);
        for p in &batch { p.page().unlock(); }
        if let Err(e) = r {
            // Leave nothing half-read in the cache.
            for p in batch.drain(..) { self.remove_page(p); }
            return Err(e);
        }
        Ok(batch.swap_remove(0))
    }

    fn ra_hit(&self, index: u64) { self.ra_next.store(index + 1, Ordering::Relaxed); }

    fn ra_window_for(&self, index: u64) -> u64 {
        let seq = index == self.ra_next.load(Ordering::Relaxed) || index == 0;
        let w = if seq { (self.ra_window.load(Ordering::Relaxed) * 2).clamp(4, RA_MAX) } else { 1 };
        self.ra_window.store(w, Ordering::Relaxed);
        self.ra_next.store(index + 1, Ordering::Relaxed);
        w
    }

    /// Read consecutive locked pages from storage and mark them uptodate.
    fn fill(&self, pages: &[&PageRef]) -> Result<()> {
        let start = pages[0].index();
        let mut bufs: Vec<&mut [u8]> = pages.iter().map(|p| p.bytes()).collect();
        self.ops.readpages(start, &mut bufs)?;
        for p in pages { p.page().set(PG_UPTODATE); }
        Ok(())
    }

    /// Page `index`, locked, for writing bytes [from, to) of it. Read from storage first
    /// only if the write doesn't cover the whole page and the page isn't valid yet.
    /// `beyond_eof`: the page starts at or after the end of the file (nothing to read).
    pub fn grab_for_write(&self, index: u64, from: usize, to: usize, beyond_eof: bool) -> Result<PageRef> {
        loop {
            if let Some(p) = self.find_get_page(index) {
                p.page().lock();
                if p.page().mapping.load(Ordering::Acquire) != self.id() { p.page().unlock(); continue; } // truncated meanwhile
                if !p.page().test(PG_UPTODATE) {
                    if from == 0 && to == PAGE || beyond_eof {
                        if beyond_eof { p.bytes().fill(0); }
                    } else if let Err(e) = self.fill(&[&p]) { p.page().unlock(); return Err(e); }
                }
                return Ok(p);
            }
            let (p, new) = self.add_locked(index)?;
            if !new { continue; }
            if !(from == 0 && to == PAGE) {
                if beyond_eof { p.bytes().fill(0); }
                else if let Err(e) = self.fill(&[&p]) { p.page().unlock(); self.remove_page(p); return Err(e); }
            }
            return Ok(p);
        }
    }

    /// Mark sectors `mask` of a (locked, uptodate) page dirty.
    pub fn set_dirty(&self, p: &PageRef, mask: u8) {
        p.page().set(PG_UPTODATE);
        let was = p.page().test(PG_DIRTY);
        p.page().mark_dirty_sectors(mask);
        if !self.ops.backed() {
            // Memory-only: the page is the data. Never reclaimed, never written back.
            lru_del(p.page());
            return;
        }
        if !was {
            self.dirty.lock().insert(p.index());
            DIRTY_PAGES.fetch_add(1, Ordering::Relaxed);
            if !self.registered.swap(true, Ordering::AcqRel) {
                let me = self.me.lock().clone();
                DIRTY_MAPPINGS.lock().insert(self.id(), me);
            }
            if DIRTY_PAGES.load(Ordering::Relaxed) > dirty_background() { kick_flusher(); }
        }
    }

    /// Forget the dirty state of sectors `mask` of page `index` (their storage is gone).
    pub fn discard_sectors(&self, index: u64, mask: u8) {
        let Some(p) = self.find_get_page(index) else { return };
        p.page().lock();
        let left = p.page().take_dirty() & !mask;
        if left != 0 {
            p.page().mark_dirty_sectors(left);
        } else if self.dirty.lock().remove(&index) {
            DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed);
        }
        p.page().unlock();
    }

    /// Take a page out of the cache (it must not be in use by I/O: the caller holds it
    /// locked or knows it is idle). Dirty data is discarded.
    fn remove_page(&self, p: PageRef) {
        let index = p.index();
        lru_del(p.page()); // first, so reclaim can't pick it while it leaves the tree
        let removed = {
            let mut tree = self.pages.lock();
            match tree.get(&index) {
                Some(&pa) if pa == p.phys() => { tree.remove(&index); true }
                _ => false,
            }
        };
        if !removed { return; }
        if self.dirty.lock().remove(&index) { DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed); }
        let pg = p.page();
        pg.take_dirty();
        pg.clear(PG_PAGECACHE | PG_UPTODATE);
        pg.mapping.store(0, Ordering::Release);
        CACHED.fetch_sub(1, Ordering::Relaxed);
        page::put_page(p.phys()); // the cache's reference
        drop(p);
    }

    /// Drop pages from index `from` on (truncate). Waits for I/O on them.
    pub fn truncate_from(&self, from: u64) {
        loop {
            let next = self.pages.lock().range(from..).next().map(|(&i, _)| i);
            let Some(i) = next else { return };
            let Some(p) = self.find_get_page(i) else { continue };
            p.page().lock(); // waits for I/O on it
            self.remove_page(p.clone());
            p.page().unlock();
        }
    }

    /// Drop every clean page that nobody else uses (drop_caches, umount).
    pub fn invalidate_clean(&self) -> usize {
        let idx: Vec<u64> = self.pages.lock().keys().copied().collect();
        let mut n = 0;
        for i in idx {
            let Some(p) = self.find_get_page(i) else { continue };
            let pg = p.page();
            if pg.test(PG_DIRTY) || pg.test(PG_LOCKED) || pg.count() > 2 || pg.pincount.load(Ordering::Relaxed) != 0 { continue; }
            self.remove_page(p);
            n += 1;
        }
        n
    }

    /// Write back dirty pages (all of them; `wait` is implied: this is synchronous),
    /// including those dirtied through shared mappings (`mm::harvest_dirty`).
    pub fn writeback(&self) -> Result<()> {
        if !self.ops.backed() { return Ok(()); }
        crate::mm::harvest_dirty(Some(self));
        self.writeback_cached()
    }

    /// Write back the pages the cache knows are dirty. Consecutive dirty pages go to
    /// `writepages` together, up to 64 at a time.
    pub fn writeback_cached(&self) -> Result<()> {
        if !self.ops.backed() { return Ok(()); }
        let _w = self.wb_lock.lock();
        let mut res = Ok(());
        loop {
            let run: Vec<u64> = {
                let d = self.dirty.lock();
                let mut it = d.iter().copied();
                let Some(first) = it.next() else { break };
                let mut v = alloc::vec![first];
                for i in it { if i == *v.last().unwrap() + 1 && v.len() < 64 { v.push(i) } else { break } }
                v
            };
            // Lock the pages, take their dirty bits, write, unlock.
            let mut pages: Vec<PageRef> = Vec::new();
            let mut masks: Vec<u8> = Vec::new();
            for &i in &run {
                let removed = self.dirty.lock().remove(&i);
                if removed { DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed); }
                let Some(p) = self.find_get_page(i) else { continue };
                p.page().lock();
                let m = p.page().take_dirty();
                if m == 0 || p.page().mapping.load(Ordering::Acquire) != self.id() { p.page().unlock(); continue; }
                if pages.last().is_some_and(|l| l.index() + 1 != i) {
                    res = res.and(self.write_run(&mut pages, &mut masks, false));
                }
                pages.push(p);
                masks.push(m);
            }
            res = res.and(self.write_run(&mut pages, &mut masks, false));
        }
        if self.dirty.lock().is_empty() {
            self.registered.store(false, Ordering::Release);
            DIRTY_MAPPINGS.lock().remove(&self.id());
        }
        res
    }

    /// Write back every dirty page without waiting for page locks: one someone holds
    /// locked (a writer, maybe waiting for this very commit) is written as it is and
    /// stays dirty. For a journal commit (ext2/journal.rs): file data before the
    /// metadata that points at it, without waiting on a page lock held by a writer that
    /// is itself waiting for the commit.
    pub fn writeback_nowait(&self) -> Result<()> { self.writeback_busy(true) }

    /// Write back the dirty pages that can be had without waiting: one someone holds
    /// locked is left for later. For reclaim, which may run inside a journal handle (an
    /// allocation): waiting there on a page lock held by a writer that waits for the
    /// journal would deadlock. The same goes for the filesystem's own lock of the file:
    /// EAGAIN if that is taken (`try_writepages`).
    pub fn writeback_unlocked(&self) -> Result<()> { self.writeback_busy(false) }

    fn writeback_busy(&self, write_locked: bool) -> Result<()> {
        if !self.ops.backed() { return Ok(()); }
        // No `wb_lock` (another writeback may be waiting on such a page lock): pages are
        // claimed by their locks, and the filesystem serialises the writes.
        let idx: Vec<u64> = self.dirty.lock().iter().copied().collect();
        let mut res = Ok(());
        let mut pages: Vec<PageRef> = Vec::new();
        let mut masks: Vec<u8> = Vec::new();
        for i in idx {
            if res == Err(EAGAIN) { break; } // the file is busy: so it would be for the rest
            let Some(p) = self.find_get_page(i) else { continue };
            if !p.page().trylock() {
                if write_locked && p.page().test(PG_DIRTY) && p.page().test(PG_UPTODATE) && p.page().mapping.load(Ordering::Acquire) == self.id() {
                    res = res.and(self.ops.writepages(i, &[&*p.bytes()], &[0xff]));
                }
                continue;
            }
            if self.dirty.lock().remove(&i) { DIRTY_PAGES.fetch_sub(1, Ordering::Relaxed); }
            let m = p.page().take_dirty();
            if m == 0 || p.page().mapping.load(Ordering::Acquire) != self.id() { p.page().unlock(); continue; }
            if pages.last().is_some_and(|l| l.index() + 1 != i) || pages.len() >= 64 {
                res = res.and(self.write_run(&mut pages, &mut masks, !write_locked));
            }
            pages.push(p);
            masks.push(m);
        }
        res.and(self.write_run(&mut pages, &mut masks, !write_locked))
    }

    /// Write consecutive locked pages and unlock them. `try_only`: for reclaim.
    fn write_run(&self, pages: &mut Vec<PageRef>, masks: &mut Vec<u8>, try_only: bool) -> Result<()> {
        if pages.is_empty() { return Ok(()); }
        let bufs: Vec<&[u8]> = pages.iter().map(|p| &*p.bytes()).collect();
        let start = pages[0].index();
        let r = if try_only { self.ops.try_writepages(start, &bufs, masks) } else { self.ops.writepages(start, &bufs, masks) };
        for (p, &m) in pages.iter().zip(masks.iter()) {
            if r.is_err() {
                // Keep the data: dirty again, retried by the next writeback.
                p.page().mark_dirty_sectors(m);
                if self.dirty.lock().insert(p.index()) { DIRTY_PAGES.fetch_add(1, Ordering::Relaxed); }
            }
            p.page().unlock();
        }
        pages.clear();
        masks.clear();
        if r.is_err_and(|e| !(try_only && e == EAGAIN)) { WRITEBACK_ERRORS.fetch_add(1, Ordering::Relaxed); }
        r
    }

    /// Read bytes at `pos` of a file of length `size` through the cache.
    pub fn read(&self, size: u64, pos: u64, out: &mut [u8]) -> Result<usize> {
        if pos >= size { return Ok(0); }
        let n = (out.len() as u64).min(size - pos) as usize;
        let mut done = 0;
        while done < n {
            let p = pos + done as u64;
            let (idx, off) = (p / PAGE as u64, (p % PAGE as u64) as usize);
            let len = (PAGE - off).min(n - done);
            let pg = self.read_page(idx, true)?;
            out[done..done + len].copy_from_slice(&pg.bytes()[off..off + len]);
            done += len;
        }
        Ok(n)
    }
}

impl Drop for AddressSpace {
    fn drop(&mut self) {
        DIRTY_MAPPINGS.lock().remove(&self.id());
        // Out of the tree, then each page off the LRU before it is released, so every
        // page is off the LRU by the time this returns (reclaim follows a page's mapping
        // pointer only under the LRU lock, and lets go of pages missing from the tree).
        // No list of the pages is made: this runs when memory is short too (a big
        // shared mapping going away is what frees it).
        let pages = core::mem::take(&mut *self.pages.lock());
        let ndirty = core::mem::take(&mut *self.dirty.lock()).len();
        DIRTY_PAGES.fetch_sub(ndirty as u64, Ordering::Relaxed);
        for (_, pa) in pages {
            let pg = page::page(pa);
            lru_del(pg);
            pg.take_dirty();
            pg.clear(PG_PAGECACHE | PG_UPTODATE);
            pg.mapping.store(0, Ordering::Release);
            CACHED.fetch_sub(1, Ordering::Relaxed);
            page::put_page(pa);
        }
    }
}

pub static WRITEBACK_ERRORS: AtomicU64 = AtomicU64::new(0);

/// Drop the cached pages of `inode` past `size` and zero the tail of the last partial
/// page (marking it dirty, so storage gets the zeros too).
pub fn truncate_pages(inode: &InodeRef, size: u64) {
    let Some(m) = &inode.mapping else { return };
    let first_gone = size.div_ceil(PAGE as u64);
    m.truncate_from(first_gone);
    // Mapped pages past the end go from every address space; so does the partial last
    // page, so its next write fault allocates storage again (`page_mkwrite`).
    crate::mm::unmap_mapping_range(m, size / PAGE as u64);
    let off = (size % PAGE as u64) as usize;
    if off != 0 && size < inode.size() {
        if let Ok(p) = m.read_page(size / PAGE as u64, false) {
            p.page().lock();
            p.bytes()[off..].fill(0);
            m.set_dirty(&p, page::sectors_for(off, PAGE));
            p.page().unlock();
        }
    }
}

// ---------------- frames for the cache ----------------

/// Frames kept free for allocations that cannot wait for reclaim (anonymous memory
/// under `MEMORY`, interrupt handlers, page tables).
pub fn low_watermark() -> u64 {
    let total = crate::frame::stats().total_frames;
    (total / 32).max(1024) // >= 4 MiB
}

fn alloc_cache_frame() -> Result<PhysAddr> {
    if crate::frame::free_frames() < low_watermark() && crate::process::can_sleep() {
        reclaim((low_watermark() / 4).max(64) as usize);
    }
    if let Some(f) = crate::frame::alloc_frame() { return Ok(f); }
    if crate::process::can_sleep() {
        reclaim(256);
        if let Some(f) = crate::frame::alloc_frame() { return Ok(f); }
    }
    Err(ENOMEM)
}

/// Make sure `pages` frames (plus the reserve) are free before an allocation that will
/// run under `MEMORY` and cannot reclaim itself. Best effort.
pub fn ensure_free(pages: u64) {
    if !crate::process::can_sleep() { return; }
    let want = pages.saturating_add(low_watermark());
    let mut tries = 0;
    while crate::frame::free_frames() < want && tries < 8 {
        let need = (want - crate::frame::free_frames()) as usize;
        if reclaim(need.max(64)) == 0 { tries += 4; }
        tries += 1;
    }
}

// ---------------- LRU and reclaim ----------------

struct LruList { head: u64, tail: u64, len: u64 }

/// Clean-able page-cache pages, most recently added at `head`. Links are pfns in
/// `Page::lru_prev/lru_next`.
static LRU: SpinLockNoIrq<LruList> = SpinLockNoIrq::new(LruList { head: 0, tail: 0, len: 0 });

fn lru_add(p: &Page) {
    let mut l = LRU.lock();
    if p.test(PG_LRU) { return; }
    let pfn = p.pfn();
    p.lru_prev.store(0, Ordering::Relaxed);
    p.lru_next.store(l.head as u32, Ordering::Relaxed);
    if l.head != 0 { page::pfn_to_page(l.head).unwrap().lru_prev.store(pfn as u32, Ordering::Relaxed); }
    l.head = pfn;
    if l.tail == 0 { l.tail = pfn; }
    l.len += 1;
    p.set(PG_LRU);
}

fn lru_unlink(l: &mut LruList, p: &Page) {
    let (prev, next) = (p.lru_prev.load(Ordering::Relaxed) as u64, p.lru_next.load(Ordering::Relaxed) as u64);
    if prev != 0 { page::pfn_to_page(prev).unwrap().lru_next.store(next as u32, Ordering::Relaxed); } else { l.head = next; }
    if next != 0 { page::pfn_to_page(next).unwrap().lru_prev.store(prev as u32, Ordering::Relaxed); } else { l.tail = prev; }
    p.lru_prev.store(0, Ordering::Relaxed);
    p.lru_next.store(0, Ordering::Relaxed);
    l.len -= 1;
    p.clear(PG_LRU);
}

fn lru_del(p: &Page) {
    let mut l = LRU.lock();
    if p.test(PG_LRU) { lru_unlink(&mut l, p); }
}

pub fn lru_len() -> u64 { LRU.lock().len }

/// A memory-pressure callback (the dentry cache): free up to `n` objects, return how many.
pub type Shrinker = fn(usize) -> usize;
static SHRINKERS: SpinLockNoIrq<Vec<Shrinker>> = SpinLockNoIrq::new(Vec::new());

pub fn register_shrinker(s: Shrinker) { SHRINKERS.lock().push(s); }

pub static RECLAIMED: AtomicU64 = AtomicU64::new(0);
static RECLAIMING: AtomicUsize = AtomicUsize::new(0);

/// Free up to `want` frames from the page cache. Must be able to sleep (it may write
/// dirty pages back). Returns the number freed.
pub fn reclaim(want: usize) -> usize {
    if RECLAIMING.fetch_add(1, Ordering::AcqRel) > 0 {
        // Someone is already reclaiming (we slept in their writeback): just scan.
        let n = scan_lru(want);
        RECLAIMING.fetch_sub(1, Ordering::AcqRel);
        return n;
    }
    let mut freed = scan_lru(want);
    if freed < want && dirty_pages() > 0 {
        // Clean pages ran out: write dirty ones back, then try again.
        writeback_some(want - freed);
        freed += scan_lru(want - freed);
    }
    if freed < want {
        let shrinkers: Vec<Shrinker> = SHRINKERS.lock().clone();
        for s in shrinkers { s(1024); }
        freed += scan_lru(want - freed);
    }
    if freed < want {
        // The cache is spent: swap out idle anonymous memory (if there is swap).
        freed += crate::mm::swap::swap_out(want - freed);
    }
    RECLAIMING.fetch_sub(1, Ordering::AcqRel);
    RECLAIMED.fetch_add(freed as u64, Ordering::Relaxed);
    freed
}

/// Drop every clean, unused page-cache page (/proc/sys/vm/drop_caches). Returns how
/// many went.
pub fn drop_clean() -> usize {
    let mut total = 0;
    // In batches (each frees what it found before the next): memory may be short.
    // Referenced pages get a second chance, so it takes two empty rounds to be done.
    let mut empty = 0;
    while empty < 2 {
        let n = scan_lru(4096);
        total += n;
        if n == 0 { empty += 1; }
    }
    total
}

/// One pass over the LRU from the cold end: drop clean, idle pages; give recently
/// referenced ones a second chance; skip busy ones.
fn scan_lru(want: usize) -> usize {
    let mut victims: Vec<PhysAddr> = Vec::new();
    {
        let mut l = LRU.lock();
        // Look at a bounded number of pages per call (the lock keeps interrupts off):
        // with the LRU full of busy pages (mlocked shared memory, say) a pass over all of
        // it frees nothing, and the fault path asks again for every page.
        let mut budget = (l.len * 2).min((want as u64).saturating_mul(16).saturating_add(512));
        while victims.len() < want && budget > 0 && l.tail != 0 {
            budget -= 1;
            let p = page::pfn_to_page(l.tail).unwrap();
            lru_unlink(&mut l, p);
            let busy = p.count() != 1 || p.flags() & (PG_LOCKED | PG_DIRTY) != 0
                || p.pincount.load(Ordering::Relaxed) != 0 || p.mapcount.load(Ordering::Relaxed) != 0;
            if busy || p.test(PG_REFERENCED) {
                p.clear(PG_REFERENCED);
                // Back to the head: busy pages and recently used ones stay cached.
                let pfn = p.pfn();
                p.lru_next.store(l.head as u32, Ordering::Relaxed);
                p.lru_prev.store(0, Ordering::Relaxed);
                if l.head != 0 { page::pfn_to_page(l.head).unwrap().lru_prev.store(pfn as u32, Ordering::Relaxed); }
                l.head = pfn;
                if l.tail == 0 { l.tail = pfn; }
                l.len += 1;
                p.set(PG_LRU);
                continue;
            }
            // Idle and clean: out of its mapping. The mapping is alive: an address space
            // takes its pages off the LRU (under this lock) before it goes away.
            let m = unsafe { &*(p.mapping.load(Ordering::Acquire) as *const AddressSpace) };
            let idx = p.index.load(Ordering::Relaxed);
            let mut tree = m.pages.lock();
            if tree.get(&idx) != Some(&p.phys()) { continue; } // leaving the cache anyway
            tree.remove(&idx);
            drop(tree);
            p.clear(PG_PAGECACHE | PG_UPTODATE);
            p.mapping.store(0, Ordering::Release);
            victims.push(p.phys());
        }
    }
    let n = victims.len();
    CACHED.fetch_sub(n as u64, Ordering::Relaxed);
    for pa in victims { page::put_page(pa); }
    n
}

// ---------------- writeback ----------------

/// Dirty pages above which the flusher starts early (10% of RAM).
pub fn dirty_background() -> u64 { crate::frame::stats().total_frames / 10 }
/// Dirty pages above which writers write back themselves (20% of RAM).
pub fn dirty_limit() -> u64 { crate::frame::stats().total_frames / 5 }

fn dirty_mappings(filter: impl Fn(&AddressSpace) -> bool) -> Vec<Arc<AddressSpace>> {
    DIRTY_MAPPINGS.lock().values().filter_map(|w| w.upgrade()).filter(|m| filter(m)).collect()
}

/// Write back every dirty page (sync, the flusher).
pub fn writeback_all() -> Result<()> {
    crate::mm::harvest_dirty(None);
    let mut res = Ok(());
    for m in dirty_mappings(|_| true) { if let Err(e) = m.writeback_cached() { res = Err(e); } }
    res
}

/// Write back the pages of one filesystem: file data first, then the block device's
/// (metadata) pages, so metadata never points at data that isn't there yet.
pub fn writeback_sb(sb: &SuperBlock, _wait: bool) -> Result<()> {
    super::mount::run_deferred();
    crate::mm::harvest_dirty(None);
    let id = sb as *const SuperBlock as usize;
    let mut res = Ok(());
    for m in dirty_mappings(|m| m.sb == id) { if let Err(e) = m.writeback_cached() { res = Err(e); } }
    res
}

/// Write back about `n` pages, oldest mappings first (reclaim).
fn writeback_some(n: usize) {
    let mut done = 0;
    for m in dirty_mappings(|_| true) {
        if done >= n { break; }
        let before = m.ndirty();
        // Not `writeback`: reclaim may run inside a page fault, under that address
        // space's VMA lock, which harvesting would take. Nor waiting on page locks (see
        // `writeback_unlocked`).
        let _ = m.writeback_unlocked();
        done += before.saturating_sub(m.ndirty()); // what was busy is still dirty
    }
}

/// A writer just dirtied pages of `m`: past the dirty limit it writes back itself.
pub fn balance_dirty(m: &AddressSpace) {
    if dirty_pages() > dirty_limit() { let _ = m.writeback_cached(); }
}

static FLUSH_WQ: WaitQueue = WaitQueue::new();
static FLUSH_KICK: AtomicBool = AtomicBool::new(false);
static FLUSHER: spin::Once<crate::kthread::Kthread> = spin::Once::new();
pub static FLUSHER_RUNS: AtomicU64 = AtomicU64::new(0);

fn kick_flusher() {
    FLUSH_KICK.store(true, Ordering::Release);
    FLUSH_WQ.wake_all();
}

/// Start the writeback thread: every `WRITEBACK_INTERVAL_MS` (a timed wait, so a 4a
/// kernel timer) or when kicked, it writes back all dirty pages and filesystem
/// metadata, and tops up the free-frame reserve from the cache (kswapd's job).
pub fn start_flusher() {
    FLUSHER.call_once(|| crate::kthread::spawn("flush", || {
        loop {
            FLUSH_WQ.wait_event_timeout(|| FLUSH_KICK.load(Ordering::Acquire) || crate::kthread::kthread_should_stop(),
                WRITEBACK_INTERVAL_MS * 1_000_000);
            if crate::kthread::kthread_should_stop() { return 0; }
            FLUSH_KICK.store(false, Ordering::Release);
            FLUSHER_RUNS.fetch_add(1, Ordering::Relaxed);
            let _ = super::mount::sync_all();
            if crate::frame::free_frames() < low_watermark() { reclaim(low_watermark() as usize / 4); }
        }
    }));
}

/// Wake the flusher now (memory pressure, tests).
pub fn wakeup_flusher() { kick_flusher(); }
