//! Per-frame metadata: one `Page` for every physical frame the buddy allocator manages
//! (Linux's `struct page`), in an array indexed by page frame number.
//!
//! The array is carved out of usable RAM at boot together with the buddy allocator's
//! state bytes (`frame::init`), so it never touches the kernel heap.
//!
//! ## Reference counting
//!
//! `refcount` is the single reference count of a frame, whoever uses it:
//!
//! - The buddy allocator hands out frames with `refcount == 1` and takes them back at 0.
//!   Kernel-internal users (page tables, DMA buffers, the heap) just allocate and free;
//!   they never look at the count.
//! - Anonymous user memory: every PTE that maps the frame holds one reference. fork()
//!   shares frames copy-on-write by taking a reference per extra mapping (`get_page`),
//!   and sets `PG_COW`; unmapping drops one (`put_page`), and the last drop frees it.
//!   A COW fault copies when `refcount > 1`, and simply makes the PTE writable when the
//!   faulting address space is the only user left.
//! - Page-cache pages: the cache itself holds one reference; every lookup returns the
//!   frame with one more (`PageRef`, dropped when done). Every user PTE mapping a cached
//!   page (file mmap, program text) holds one reference and one `mapcount`, exactly like
//!   anonymous pages. Reclaim only frees a cached page whose count is exactly 1 (only
//!   the cache), with no mappings, and that is clean, unlocked and not pinned: mapped
//!   pages are not reclaimed (no reverse map yet).
//! - Device memory mapped into user space (`/dev/mem`, `/dev/fb0`, DMA buffers via
//!   `remap_pfn_range`) is mapped by SPECIAL PTEs that hold no reference at all.
//! - Pins (`pincount`) are for memory a device or the kernel must not lose even if the
//!   page is otherwise idle (DMA to a user buffer, a page mapped by a driver). A pin also
//!   holds a reference.
//!
//! ## Flags
//!
//! `PG_LOCKED` serializes I/O on a page (reading it in, writing it back): waiters sleep
//! on `PAGE_WQ`. `PG_UPTODATE` means the contents are valid. `PG_DIRTY` means they differ
//! from the backing store; which 512-byte sectors are dirty is kept in bits 16..24
//! (`dirty_sectors`) so a block-device page holding unrelated filesystem blocks only
//! writes back the ones that changed. `PG_PAGECACHE` pages belong to an address space
//! (`mapping`, `index`); `PG_LRU` ones are on the page-cache LRU (`lru_prev/next`, pfns).
//! `PG_ANON` marks anonymous user memory and `PG_COW` an anonymous frame currently
//! shared copy-on-write.
//!
//! Locking: the atomics make individual updates safe; compound changes are covered by
//! the lock of whoever owns the page at that moment: `MEMORY` for user mappings, the
//! address space's page-tree lock for `mapping`/`index`, the LRU lock for the LRU links
//! (see the order in sync/mod.rs).
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use x86_64::PhysAddr;

pub const PG_LOCKED: u32 = 1 << 0;
pub const PG_UPTODATE: u32 = 1 << 1;
pub const PG_DIRTY: u32 = 1 << 2;
pub const PG_PAGECACHE: u32 = 1 << 3;
pub const PG_ANON: u32 = 1 << 4;
pub const PG_COW: u32 = 1 << 5;
pub const PG_LRU: u32 = 1 << 6;
pub const PG_WRITEBACK: u32 = 1 << 7;
/// Referenced since the reclaim scan last looked (second chance).
pub const PG_REFERENCED: u32 = 1 << 8;
/// The first frame of a compound block C code allocated (alloc_pages with
/// __GFP_COMP: kc::mm); `index` holds the block's order. Its references are the
/// block's: when the last goes, so do the other frames' allocation references.
pub const PG_C_COMPOUND: u32 = 1 << 9;
/// Bits 16..24: which of the 8 sectors of the page are dirty.
const DIRTY_SHIFT: u32 = 16;
const DIRTY_MASK: u32 = 0xFF << DIRTY_SHIFT;

/// Metadata of one physical frame (40 bytes).
#[repr(C)]
pub struct Page {
    /// References (see the module docs). 0 = free (owned by the buddy allocator).
    pub refcount: AtomicU32,
    /// `PG_*` bits plus the dirty-sector mask.
    pub flags: AtomicU32,
    /// User page-table entries mapping this frame.
    pub mapcount: AtomicU32,
    /// Pins: the frame must stay where it is and stay allocated.
    pub pincount: AtomicU32,
    /// Page cache: the owning `AddressSpace` (an `Arc::as_ptr`), 0 for none.
    pub mapping: AtomicUsize,
    /// Page cache: page index within the mapping.
    pub index: AtomicU64,
    /// LRU links (page frame numbers, 0 = none: frame 0 is never managed).
    pub lru_prev: AtomicU32,
    pub lru_next: AtomicU32,
}

const _: () = assert!(core::mem::size_of::<Page>() == 40);

/// The array's address (frame 0's entry): C's `struct page *rk_vmemmap`.
#[export_name = "rk_vmemmap"]
static BASE: AtomicUsize = AtomicUsize::new(0);
static MAX_PFN: AtomicU64 = AtomicU64::new(0);

/// Bytes of metadata needed for frames `0..=max_pfn`.
pub const fn array_bytes(max_pfn: u64) -> u64 { (max_pfn + 1) * core::mem::size_of::<Page>() as u64 }

/// Install the (zeroed) array at virtual address `base`. Called once by `frame::init`.
///
/// # Safety
/// `base` must point to `array_bytes(max_pfn)` zeroed bytes that live forever.
pub unsafe fn init(base: usize, max_pfn: u64) {
    MAX_PFN.store(max_pfn, Ordering::Relaxed);
    BASE.store(base, Ordering::Release);
}

pub fn max_pfn() -> u64 { MAX_PFN.load(Ordering::Relaxed) }

/// The metadata of frame `pfn`, if it is one the allocator manages.
pub fn pfn_to_page(pfn: u64) -> Option<&'static Page> {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 || pfn == 0 || pfn > MAX_PFN.load(Ordering::Relaxed) { return None; }
    Some(unsafe { &*(base as *const Page).add(pfn as usize) })
}

/// The metadata of the frame containing `addr`.
pub fn page_of(addr: PhysAddr) -> Option<&'static Page> { pfn_to_page(addr.as_u64() / 4096) }

/// Like `page_of`, for frames that must be managed (panics otherwise).
pub fn page(addr: PhysAddr) -> &'static Page {
    page_of(addr).unwrap_or_else(|| panic!("frame {:#x} has no metadata", addr.as_u64()))
}

impl Page {
    pub fn pfn(&self) -> u64 {
        let base = BASE.load(Ordering::Relaxed);
        (self as *const Page as usize - base) as u64 / core::mem::size_of::<Page>() as u64
    }
    pub fn phys(&self) -> PhysAddr { PhysAddr::new(self.pfn() * 4096) }
    /// The frame's bytes through the physical-memory map.
    pub fn data(&self) -> *mut u8 { (crate::memory::phys_offset() + self.pfn() * 4096) as *mut u8 }

    pub fn flags(&self) -> u32 { self.flags.load(Ordering::Acquire) }
    pub fn test(&self, f: u32) -> bool { self.flags() & f != 0 }
    pub fn set(&self, f: u32) { self.flags.fetch_or(f, Ordering::AcqRel); }
    pub fn clear(&self, f: u32) { self.flags.fetch_and(!f, Ordering::AcqRel); }
    /// Set `f`, returning whether it was already set.
    pub fn test_and_set(&self, f: u32) -> bool { self.flags.fetch_or(f, Ordering::AcqRel) & f != 0 }

    pub fn count(&self) -> u32 { self.refcount.load(Ordering::Acquire) }

    /// Mark sectors `mask` (bit i = bytes 512*i..512*(i+1)) dirty.
    pub fn mark_dirty_sectors(&self, mask: u8) {
        self.flags.fetch_or(PG_DIRTY | (mask as u32) << DIRTY_SHIFT, Ordering::AcqRel);
    }
    /// Which sectors are dirty (0 when the page is clean).
    pub fn dirty_sectors(&self) -> u8 { ((self.flags() & DIRTY_MASK) >> DIRTY_SHIFT) as u8 }
    /// Clear the dirty state, returning the sectors that were dirty.
    pub fn take_dirty(&self) -> u8 {
        let old = self.flags.fetch_and(!(PG_DIRTY | DIRTY_MASK), Ordering::AcqRel);
        if old & PG_DIRTY == 0 { 0 } else { ((old & DIRTY_MASK) >> DIRTY_SHIFT) as u8 }
    }

    /// Bytes covered by a dirty-sector mask.
    pub fn sector_range(mask: u8) -> impl Iterator<Item = (usize, usize)> {
        // Runs of consecutive set bits as (byte offset, length).
        let mut i = 0usize;
        core::iter::from_fn(move || {
            while i < 8 && mask & (1 << i) == 0 { i += 1; }
            if i >= 8 { return None; }
            let s = i;
            while i < 8 && mask & (1 << i) != 0 { i += 1; }
            Some((s * 512, (i - s) * 512))
        })
    }
}

/// The sectors of a page touched by bytes `[from, to)` of it.
pub fn sectors_for(from: usize, to: usize) -> u8 {
    if from >= to { return 0; }
    let (a, b) = (from / 512, (to - 1) / 512);
    let mut m = 0u8;
    for s in a..=b.min(7) { m |= 1 << s; }
    m
}

/// Called by the buddy allocator for every frame it hands out.
pub(crate) fn on_alloc(pfn: u64) {
    if let Some(p) = pfn_to_page(pfn) {
        p.refcount.store(1, Ordering::Relaxed);
        p.flags.store(0, Ordering::Relaxed);
        p.mapcount.store(0, Ordering::Relaxed);
        p.pincount.store(0, Ordering::Relaxed);
        p.mapping.store(0, Ordering::Relaxed);
        p.index.store(0, Ordering::Relaxed);
        p.lru_prev.store(0, Ordering::Relaxed);
        p.lru_next.store(0, Ordering::Relaxed);
    }
}

/// Called by the buddy allocator for every frame it takes back.
pub(crate) fn on_free(pfn: u64) {
    if let Some(p) = pfn_to_page(pfn) {
        let f = p.flags.load(Ordering::Relaxed);
        assert!(f & (PG_PAGECACHE | PG_LRU) == 0, "freeing frame {:#x} still in the page cache (flags {:#x})", pfn * 4096, f);
        assert!(p.pincount.load(Ordering::Relaxed) == 0, "freeing pinned frame {:#x}", pfn * 4096);
        p.refcount.store(0, Ordering::Relaxed);
        p.flags.store(0, Ordering::Relaxed);
        p.mapping.store(0, Ordering::Relaxed);
        p.mapcount.store(0, Ordering::Relaxed);
    }
}

/// Take one more reference to a frame.
pub fn get_page(addr: PhysAddr) {
    let old = page(addr).refcount.fetch_add(1, Ordering::AcqRel);
    assert!(old != 0, "get_page on free frame {:#x}", addr.as_u64());
}

/// Drop a reference; the frame goes back to the buddy allocator at zero.
/// Returns the remaining count.
pub fn put_page(addr: PhysAddr) -> u32 {
    let p = page(addr);
    let old = p.refcount.fetch_sub(1, Ordering::AcqRel);
    assert!(old != 0, "put_page on free frame {:#x}", addr.as_u64());
    if old == 1 {
        // A C compound block's first frame: the block's other frames go too (each
        // when nothing else holds it).
        let order = if p.test(PG_C_COMPOUND) { p.index.load(Ordering::Relaxed) } else { 0 };
        crate::frame::free_frame_unchecked(addr);
        for i in 1..1u64 << order { put_page(PhysAddr::new(addr.as_u64() + i * 4096)); }
    }
    old - 1
}

/// Pin a frame (takes a reference too). The frame cannot be reclaimed, freed or reused
/// until `unpin_page`.
pub fn pin_page(addr: PhysAddr) {
    get_page(addr);
    page(addr).pincount.fetch_add(1, Ordering::AcqRel);
}

pub fn unpin_page(addr: PhysAddr) {
    let old = page(addr).pincount.fetch_sub(1, Ordering::AcqRel);
    assert!(old != 0, "unpin of unpinned frame {:#x}", addr.as_u64());
    put_page(addr);
}

/// Frames currently flagged `f` (walks the whole array: diagnostics, /proc/meminfo).
pub fn count_flagged(f: u32) -> u64 {
    (1..=max_pfn()).filter_map(pfn_to_page).filter(|p| p.count() != 0 && p.test(f)).count() as u64
}

// ---------------- page lock ----------------

/// Woken whenever a page is unlocked (one queue for all pages: waiters re-check their
/// own page). Fine for a few CPUs; with many, a hashed set of queues scales better.
pub static PAGE_WQ: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

impl Page {
    /// Try to lock the page without sleeping.
    pub fn trylock(&self) -> bool { !self.test_and_set(PG_LOCKED) }

    /// Lock the page, sleeping while someone else holds it (I/O in progress).
    pub fn lock(&self) {
        if self.trylock() { return; }
        PAGE_WQ.wait_event(|| self.trylock());
    }

    pub fn unlock(&self) {
        debug_assert!(self.test(PG_LOCKED));
        self.clear(PG_LOCKED);
        PAGE_WQ.wake_all();
    }

    /// Sleep until the page is unlocked (without taking the lock).
    pub fn wait_unlocked(&self) {
        if !self.test(PG_LOCKED) { return; }
        PAGE_WQ.wait_event(|| !self.test(PG_LOCKED));
    }
}
