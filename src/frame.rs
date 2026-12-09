//! Physical frame allocator: a binary buddy allocator over the boot memory map.
//!
//! * Blocks of 2^order frames, order 0 (4 KiB) ..= `MAX_ORDER` (4 MiB), each aligned to
//!   its own size. Freeing a block merges it with its buddy while the buddy is free.
//! * Two zones: `Dma32` (below 4 GiB, for devices that can only address 32 bits) and
//!   `Normal` (at or above 4 GiB). Ordinary allocations try `Normal` first so DMA32
//!   memory is kept for those who need it; `Zone::Dma32` requests never leave it.
//!   No block straddles 4 GiB because 4 GiB is aligned to every block size.
//! * Free blocks are kept on intrusive doubly linked lists stored *in the free frames
//!   themselves* (reached through the physical-memory map), and one state byte per
//!   frame records "head of a free block of order k". That byte array is carved out of
//!   usable RAM at boot, so the allocator never touches the kernel heap (the heap grows
//!   by calling us: heap -> frames must never turn into frames -> heap).
//!
//! The bootloader marks everything it used (kernel image, its page tables, the boot
//! info, the kernel stack) as non-`Usable`, so the usable regions are free when the
//! kernel starts. This allocator is created before anything else allocates frames,
//! which makes it the only source of frames: there is no earlier bump allocator whose
//! hand-outs would need to be subtracted.
//!
//! Each frame also has a `page::Page` (refcount, flags, page-cache owner) in a second
//! array carved out right after the state bytes; the allocator resets it on every
//! allocation (refcount 1) and free (refcount 0).
//!
//! Locking: one spin lock, taken with interrupts disabled. It is the innermost lock of
//! the memory subsystem (see the order in memory.rs): code holding it calls nothing that
//! takes another lock.
use bootloader_api::info::{MemoryRegion, MemoryRegionKind};
use core::sync::atomic::{AtomicU64, Ordering};
use crate::sync::SpinLock;
use x86_64::PhysAddr;

pub const PAGE: u64 = 4096;
/// Largest block: 2^10 frames = 4 MiB.
pub const MAX_ORDER: usize = 10;
const ORDERS: usize = MAX_ORDER + 1;
const DMA32_LIMIT: u64 = 1 << 32;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Zone {
    /// Physical addresses below 4 GiB.
    Dma32,
    /// Anywhere (Normal first, then DMA32).
    Any,
}

/// State byte: free-block head bit + order.
const FREE: u8 = 0x80;

struct FreeArea {
    /// Physical address of the first free block of each order (0 = empty; frame 0 is
    /// never managed).
    head: [u64; ORDERS],
    count: [u64; ORDERS],
    free_frames: u64,
    total_frames: u64,
}

impl FreeArea {
    const fn new() -> Self { FreeArea { head: [0; ORDERS], count: [0; ORDERS], free_frames: 0, total_frames: 0 } }
}

/// Free-list node, written at the start of every free block.
#[repr(C)]
struct Node { next: u64, prev: u64 }

pub struct Buddy {
    phys_offset: u64,
    /// One byte per frame from 0 to `max_pfn`.
    state: *mut u8,
    max_pfn: u64,
    /// [0] = DMA32, [1] = Normal.
    zones: [FreeArea; 2],
}

unsafe impl Send for Buddy {}

fn zone_of(addr: u64) -> usize { if addr < DMA32_LIMIT { 0 } else { 1 } }

impl Buddy {
    fn node(&self, addr: u64) -> *mut Node { (self.phys_offset + addr) as *mut Node }
    fn st(&self, pfn: u64) -> u8 { unsafe { *self.state.add(pfn as usize) } }
    fn set_st(&mut self, pfn: u64, v: u8) { unsafe { *self.state.add(pfn as usize) = v } }

    fn push(&mut self, addr: u64, order: usize) {
        let z = zone_of(addr);
        let old = self.zones[z].head[order];
        unsafe {
            self.node(addr).write(Node { next: old, prev: 0 });
            if old != 0 { (*self.node(old)).prev = addr; }
        }
        self.zones[z].head[order] = addr;
        self.zones[z].count[order] += 1;
        self.zones[z].free_frames += 1 << order;
        self.set_st(addr / PAGE, FREE | order as u8);
    }

    fn unlink(&mut self, addr: u64, order: usize) {
        let z = zone_of(addr);
        let Node { next, prev } = unsafe { self.node(addr).read() };
        if prev != 0 { unsafe { (*self.node(prev)).next = next } } else { self.zones[z].head[order] = next; }
        if next != 0 { unsafe { (*self.node(next)).prev = prev } }
        self.zones[z].count[order] -= 1;
        self.zones[z].free_frames -= 1 << order;
        self.set_st(addr / PAGE, 0);
    }

    /// Return a block, merging with free buddies.
    fn free_block(&mut self, mut addr: u64, mut order: usize) {
        let pfn = addr / PAGE;
        assert!(pfn != 0 && pfn <= self.max_pfn && addr % (PAGE << order) == 0, "free of bad frame {:#x} order {}", addr, order);
        assert!(self.st(pfn) & FREE == 0, "double free of frame {:#x}", addr);
        for p in pfn..pfn + (1 << order) { crate::page::on_free(p); }
        while order < MAX_ORDER {
            let buddy = addr ^ (PAGE << order);
            let bpfn = buddy / PAGE;
            if bpfn == 0 || bpfn > self.max_pfn || self.st(bpfn) != FREE | order as u8 { break; }
            self.unlink(buddy, order);
            addr = addr.min(buddy);
            order += 1;
        }
        self.push(addr, order);
    }

    fn alloc_in(&mut self, z: usize, order: usize) -> Option<u64> {
        let o = (order..ORDERS).find(|&o| self.zones[z].head[o] != 0)?;
        let addr = self.zones[z].head[o];
        Some(self.take(addr, o, order))
    }

    /// A block of `order` ending at or below `limit` (devices with fewer than 32
    /// address bits). Walks the DMA32 free lists: slow, but such devices are rare.
    fn alloc_below(&mut self, order: usize, limit: u64) -> Option<u64> {
        for o in order..ORDERS {
            let mut a = self.zones[0].head[o];
            while a != 0 {
                if a + (PAGE << order) <= limit { return Some(self.take(a, o, order)); }
                a = unsafe { self.node(a).read() }.next;
            }
        }
        None
    }

    /// Unlink free block `addr` of order `o` and keep its first `order` part.
    fn take(&mut self, addr: u64, o: usize, order: usize) -> u64 {
        self.unlink(addr, o);
        let mut o = o;
        while o > order {
            o -= 1;
            self.push(addr + (PAGE << o), o); // upper half goes back
        }
        for p in addr / PAGE..addr / PAGE + (1 << order) { crate::page::on_alloc(p); }
        addr
    }

    fn alloc(&mut self, order: usize, zone: Zone) -> Option<u64> {
        if order > MAX_ORDER { return None; }
        match zone {
            Zone::Dma32 => self.alloc_in(0, order),
            Zone::Any => self.alloc_in(1, order).or_else(|| self.alloc_in(0, order)),
        }
    }

    /// Add `[start, end)` (page aligned) to the free pool.
    fn add_range(&mut self, mut start: u64, end: u64) {
        while start < end {
            let mut order = MAX_ORDER;
            while order > 0 && (start % (PAGE << order) != 0 || start + (PAGE << order) > end) { order -= 1; }
            self.zones[zone_of(start)].total_frames += 1 << order;
            self.free_block(start, order);
            start += PAGE << order;
        }
    }
}

static BUDDY: SpinLock<Option<Buddy>> = SpinLock::new(None);
/// The boot memory map, kept for "is this RAM?" questions (ioremap).
static MAP: spin::Once<&'static [MemoryRegion]> = spin::Once::new();

/// Is a boot memory-map region RAM (free, used by the kernel/bootloader/firmware, or
/// ACPI tables)? Reserved ranges, MMIO and bad memory are not.
pub fn is_ram(kind: MemoryRegionKind) -> bool {
    match kind {
        MemoryRegionKind::Usable | MemoryRegionKind::Bootloader => true,
        // UEFI types: 1-7 loader/boot services/runtime code+data, conventional;
        // 9 ACPI reclaim, 10 ACPI NVS, 14 persistent memory.
        MemoryRegionKind::UnknownUefi(t) => matches!(t, 1..=7 | 9 | 10 | 14),
        // E820 types: 1 usable (already `Usable`), 3 ACPI, 4 NVS.
        MemoryRegionKind::UnknownBios(t) => matches!(t, 1 | 3 | 4),
        _ => false,
    }
}

/// Does `[start, end)` overlap memory the firmware reported as RAM (usable, used by
/// the kernel/bootloader, or ACPI tables)? Device memory never does.
pub fn overlaps_ram(start: u64, end: u64) -> bool {
    let Some(map) = MAP.get() else { return false };
    map.iter().any(|r| is_ram(r.kind) && r.start < end && start < r.end)
}

/// Whether [start, end) overlaps memory the kernel owns or may hand out: Linux's
/// "System RAM". Unlike [`overlaps_ram`], firmware-owned memory (ACPI tables and NVS,
/// UEFI runtime code/data, persistent memory) does not count, so drivers can ioremap
/// it as on Linux (NVIDIA's RM maps the ACPI RSDP).
pub fn overlaps_system_ram(start: u64, end: u64) -> bool {
    let Some(map) = MAP.get() else { return false };
    map.iter().any(|r| {
        let sys = match r.kind {
            MemoryRegionKind::Usable | MemoryRegionKind::Bootloader => true,
            // UEFI 1-4 loader/boot-services code+data, 7 conventional.
            MemoryRegionKind::UnknownUefi(t) => matches!(t, 1..=4 | 7),
            MemoryRegionKind::UnknownBios(t) => t == 1,
            _ => false,
        };
        sys && r.start < end && start < r.end
    })
}

/// The boot memory map (empty before `init`).
pub fn memory_map() -> &'static [MemoryRegion] { MAP.get().copied().unwrap_or(&[]) }
/// Frames reserved for the allocator's own state array.
static META_FRAMES: AtomicU64 = AtomicU64::new(0);

fn with<R>(f: impl FnOnce(&mut Buddy) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(BUDDY.lock().as_mut().expect("frame::init not called")))
}

fn usable(map: &[MemoryRegion]) -> impl Iterator<Item = (u64, u64)> + '_ {
    map.iter().filter(|r| r.kind == MemoryRegionKind::Usable).map(|r| {
        // Frame 0 stays out (0 means "no block" in the free lists).
        let s = ((r.start + PAGE - 1) & !(PAGE - 1)).max(PAGE);
        let e = r.end & !(PAGE - 1);
        (s, e.max(s))
    })
}

/// Build the allocator from the bootloader's memory map. Must run before anything else
/// allocates physical memory, and only once.
///
/// # Safety
/// Every `Usable` region must really be unused and mapped at `phys_offset`.
pub unsafe fn init(map: &'static [MemoryRegion], phys_offset: u64) {
    MAP.call_once(|| map);
    let max_addr = usable(map).map(|(_, e)| e).max().expect("no usable memory");
    let max_pfn = max_addr / PAGE;
    // The state bytes, then (8-byte aligned) the per-frame `Page` array (page.rs).
    let state_bytes = (max_pfn + 1 + 7) & !7;
    let meta_bytes = (state_bytes + crate::page::array_bytes(max_pfn) + PAGE - 1) & !(PAGE - 1);
    // Steal the state array from the end of the first usable region big enough.
    let (meta_region, _) = usable(map).enumerate().find(|(_, (s, e))| e - s >= meta_bytes)
        .expect("no usable region can hold the frame allocator's metadata");
    let (_, me) = usable(map).nth(meta_region).unwrap();
    let meta = me - meta_bytes;
    let state = (phys_offset + meta) as *mut u8;
    unsafe { core::ptr::write_bytes(state, 0, meta_bytes as usize) };
    unsafe { crate::page::init((phys_offset + meta + state_bytes) as usize, max_pfn) };
    let mut b = Buddy { phys_offset, state, max_pfn, zones: [FreeArea::new(), FreeArea::new()] };
    // One page below 640 KiB is kept back for the APs' real-mode startup code (smp.rs):
    // a STARTUP IPI can only point below 1 MiB, and nothing else can be counted on to
    // leave one free.
    let mut low = None;
    for (i, (s, e)) in usable(map).enumerate() {
        let e = if i == meta_region { meta } else { e };
        let mut s = s;
        if low.is_none() && s + PAGE <= e.min(LOW_LIMIT) { low = Some(s); s += PAGE; }
        b.add_range(s, e);
    }
    if let Some(l) = low { LOW_PAGE.store(l, Ordering::Relaxed); }
    META_FRAMES.store(meta_bytes / PAGE, Ordering::Relaxed);
    *BUDDY.lock() = Some(b);
}

const LOW_LIMIT: u64 = 0xA0000;
static LOW_PAGE: AtomicU64 = AtomicU64::new(0);

/// The page below 640 KiB reserved at boot for the AP startup trampoline (None if the
/// memory map had no usable low memory).
pub fn low_page() -> Option<u64> { match LOW_PAGE.load(Ordering::Relaxed) { 0 => None, p => Some(p) } }

/// Allocate 2^order physically contiguous frames, aligned to their size.
pub fn alloc_pages(order: usize, zone: Zone) -> Option<PhysAddr> {
    with(|b| b.alloc(order, zone)).map(PhysAddr::new)
}

/// Free a block from `alloc_pages` (or any aligned 2^order run of allocated frames).
pub fn free_pages(addr: PhysAddr, order: usize) { with(|b| b.free_block(addr.as_u64(), order)) }

pub fn alloc_frame() -> Option<PhysAddr> { alloc_pages(0, Zone::Any) }

/// Free a frame held by one owner (refcount 1; see page.rs). Frames shared through the
/// per-frame refcount must be released with `page::put_page` instead.
pub fn free_frame(addr: PhysAddr) {
    if let Some(p) = crate::page::page_of(addr) {
        assert!(p.count() <= 1, "free_frame of frame {:#x} with {} references", addr.as_u64(), p.count());
    }
    free_pages(addr, 0)
}

/// `free_frame` without the single-owner check (`page::put_page` dropping the last one).
pub(crate) fn free_frame_unchecked(addr: PhysAddr) { free_pages(addr, 0) }

/// Smallest order holding `pages` frames.
pub fn order_for(pages: u64) -> usize { pages.max(1).next_power_of_two().trailing_zeros() as usize }

/// Allocate exactly `pages` contiguous frames (the unused tail of the power-of-two
/// block is given back at once). Free with `free_range`.
pub fn alloc_contiguous(pages: u64, zone: Zone) -> Option<PhysAddr> {
    let order = order_for(pages);
    with(|b| {
        let a = b.alloc(order, zone)?;
        b.free_range_locked(a + pages * PAGE, (1 << order) - pages);
        Some(PhysAddr::new(a))
    })
}

/// `alloc_contiguous` for memory that must end at or below physical address `limit`
/// (e.g. a device with a 28-bit DMA mask: limit 1 << 28).
pub fn alloc_contiguous_below(pages: u64, limit: u64) -> Option<PhysAddr> {
    if limit >= DMA32_LIMIT { return alloc_contiguous(pages, Zone::Dma32); }
    let order = order_for(pages);
    with(|b| {
        let a = b.alloc_below(order, limit)?;
        b.free_range_locked(a + pages * PAGE, (1 << order) - pages);
        Some(PhysAddr::new(a))
    })
}

/// Free `pages` frames starting at `addr`, however they were allocated.
pub fn free_range(addr: PhysAddr, pages: u64) { with(|b| b.free_range_locked(addr.as_u64(), pages)) }

impl Buddy {
    fn free_range_locked(&mut self, mut a: u64, pages: u64) {
        let end = a + pages * PAGE;
        while a < end {
            let mut order = MAX_ORDER;
            while order > 0 && (a % (PAGE << order) != 0 || a + (PAGE << order) > end) { order -= 1; }
            self.free_block(a, order);
            a += PAGE << order;
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub total_frames: u64,
    pub free_frames: u64,
    pub dma32_total: u64,
    pub dma32_free: u64,
    /// Frames used by the allocator's own metadata (not included in `total_frames`).
    pub meta_frames: u64,
    /// Free blocks per order, both zones.
    pub free_blocks: [u64; ORDERS],
}

pub fn stats() -> Stats {
    with(|b| {
        let mut s = Stats {
            total_frames: b.zones[0].total_frames + b.zones[1].total_frames,
            free_frames: b.zones[0].free_frames + b.zones[1].free_frames,
            dma32_total: b.zones[0].total_frames,
            dma32_free: b.zones[0].free_frames,
            meta_frames: META_FRAMES.load(Ordering::Relaxed),
            free_blocks: [0; ORDERS],
        };
        for o in 0..ORDERS { s.free_blocks[o] = b.zones[0].count[o] + b.zones[1].count[o]; }
        s
    })
}

pub fn free_frames() -> u64 { with(|b| b.zones[0].free_frames + b.zones[1].free_frames) }
