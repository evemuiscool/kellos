//! Kernel virtual memory: vmalloc (virtually contiguous, physically scattered RAM) and
//! ioremap (device memory with a chosen cache type).
//!
//! Each lives in its own PML4 slot whose PML3 was pre-allocated at boot
//! (`memory::reserve_kernel_slots`), so mappings made here are visible in every address
//! space at once: all process PML4s point at the same PML3.
//!
//! Virtual space is handed out first-fit from a free-range map. Every allocation is
//! followed by at least one unmapped guard page, so running off the end of one
//! allocation faults instead of silently corrupting the next.
//!
//! Locking: `IOREMAP` before `VMALLOC` (never both needed today), both before the heap
//! and the frame allocator (see memory.rs). The VA maps live on the kernel heap.
//!
//! TLB: unmapping shoots the entry down on every CPU (tlb.rs) before the VA or the
//! frames can be reused.
use crate::frame;
use crate::memory::{self, pte, RegionTables, SLOT_SIZE};
use crate::pat::CacheType;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use crate::sync::SpinLock;
use x86_64::PhysAddr;

const PAGE: u64 = 4096;
const GUARD: u64 = PAGE;

/// First-fit allocator of page-aligned virtual ranges inside one region.
struct VaSpace {
    /// Free ranges: start -> length.
    free: BTreeMap<u64, u64>,
    /// Live allocations: start -> (length without guard, payload).
    used: BTreeMap<u64, (u64, Alloc)>,
}

#[derive(Clone)]
enum Alloc {
    /// vmalloc: the frames backing each page, in order.
    Ram(Vec<u64>),
    /// ioremap: physical start, cache type, page size used.
    Io { phys: u64, cache: CacheType, page: u64 },
    /// vmap: frames someone else owns, mapped in order (not freed on unmap).
    Mapped(Vec<u64>),
}

impl VaSpace {
    fn new(base: u64, size: u64) -> Self {
        let mut free = BTreeMap::new();
        free.insert(base, size);
        VaSpace { free, used: BTreeMap::new() }
    }

    /// Reserve `len` bytes + a guard page, start aligned to `align` (power of two).
    fn alloc(&mut self, len: u64, align: u64) -> Option<u64> {
        let need = len + GUARD;
        let (&start, &flen) = self.free.iter().find(|(&s, &l)| {
            let a = s.next_multiple_of(align);
            a + need <= s + l
        })?;
        let a = start.next_multiple_of(align);
        self.free.remove(&start);
        if a > start { self.free.insert(start, a - start); }
        let end = a + need;
        if end < start + flen { self.free.insert(end, start + flen - end); }
        Some(a)
    }

    /// Give `[start, start + len + GUARD)` back, merging with neighbours.
    fn release(&mut self, start: u64, len: u64) {
        let (mut s, mut l) = (start, len + GUARD);
        if let Some((&ps, &pl)) = self.free.range(..s).next_back() {
            if ps + pl == s { self.free.remove(&ps); s = ps; l += pl; }
        }
        if let Some(&nl) = self.free.get(&(s + l)) { self.free.remove(&(s + l)); l += nl; }
        self.free.insert(s, l);
    }

    fn free_bytes(&self) -> u64 { self.free.values().sum() }
}

struct Region { tables: RegionTables, va: VaSpace }

impl Region {
    fn new(slot: usize) -> Region {
        let base = memory::slot_base(slot);
        // Leave the first page of the slot unmapped too, so it is a guard as well.
        Region { tables: RegionTables::for_slot(slot), va: VaSpace::new(base + GUARD, SLOT_SIZE - GUARD) }
    }
}

static VMALLOC: SpinLock<Option<Region>> = SpinLock::new(None);
static IOREMAP: SpinLock<Option<Region>> = SpinLock::new(None);

fn with_region<R>(m: &SpinLock<Option<Region>>, slot: usize, f: impl FnOnce(&mut Region) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut g = m.lock();
        f(g.get_or_insert_with(|| Region::new(slot)))
    })
}

const RAM_FLAGS: u64 = pte::PRESENT | pte::WRITABLE | pte::NX;

/// Allocate `size` bytes of zeroed, virtually contiguous kernel memory backed by
/// individual frames (any zone). Page granular; there is a guard page after it.
pub fn vmalloc(size: usize) -> Option<*mut u8> {
    if size == 0 { return None; }
    let pages = (size as u64).div_ceil(PAGE);
    with_region(&VMALLOC, memory::VMALLOC_SLOT, |r| {
        let va = r.va.alloc(pages * PAGE, PAGE)?;
        let mut frames = Vec::with_capacity(pages as usize);
        for i in 0..pages {
            let ok = frame::alloc_frame().and_then(|f| {
                let p = f.as_u64();
                unsafe { core::ptr::write_bytes((memory::phys_offset() + p) as *mut u8, 0, PAGE as usize) };
                match r.tables.map_4k(va + i * PAGE, p, RAM_FLAGS) {
                    Ok(()) => Some(p),
                    Err(_) => { frame::free_frame(f); None }
                }
            });
            match ok {
                Some(p) => frames.push(p),
                None => {
                    for (j, &p) in frames.iter().enumerate() {
                        r.tables.unmap(va + j as u64 * PAGE);
                        frame::free_frame(PhysAddr::new(p));
                    }
                    r.va.release(va, pages * PAGE);
                    return None;
                }
            }
        }
        r.va.used.insert(va, (pages * PAGE, Alloc::Ram(frames)));
        Some(va as *mut u8)
    })
}

/// Free memory from `vmalloc`. Panics on a pointer vmalloc didn't return.
pub fn vfree(ptr: *mut u8) {
    let va = ptr as u64;
    with_region(&VMALLOC, memory::VMALLOC_SLOT, |r| {
        let Some((len, Alloc::Ram(frames))) = r.va.used.remove(&va) else { panic!("vfree of {:#x}: not a vmalloc address", va) };
        for (i, &p) in frames.iter().enumerate() {
            r.tables.unmap(va + i as u64 * PAGE);
            frame::free_frame(PhysAddr::new(p));
        }
        r.va.release(va, len);
    })
}

/// Map RAM frames that someone else owns (`frames`, page addresses, in order) at
/// consecutive kernel addresses, with cache type `cache` (Linux's vmap). Undo with
/// `vunmap`, which leaves the frames alone. A non-WB type should match the frames'
/// physical-map alias (`set_physmap_cache`), or the CPU sees one page two ways.
pub fn vmap(frames: &[u64], cache: CacheType) -> Option<u64> {
    if frames.is_empty() { return None; }
    let n = frames.len() as u64;
    let flags = RAM_FLAGS | cache.effective().pte_bits(false);
    with_region(&VMALLOC, memory::VMALLOC_SLOT, |r| {
        let va = r.va.alloc(n * PAGE, PAGE)?;
        for (i, &p) in frames.iter().enumerate() {
            if r.tables.map_4k(va + i as u64 * PAGE, p & !(PAGE - 1), flags).is_err() {
                for j in 0..i { r.tables.unmap(va + j as u64 * PAGE); }
                r.va.release(va, n * PAGE);
                return None;
            }
        }
        r.va.used.insert(va, (n * PAGE, Alloc::Mapped(frames.to_vec())));
        Some(va)
    })
}

/// Undo `vmap`. `virt` is what vmap returned.
pub fn vunmap(virt: u64) {
    with_region(&VMALLOC, memory::VMALLOC_SLOT, |r| {
        let Some((len, Alloc::Mapped(_))) = r.va.used.remove(&virt) else { panic!("vunmap of {:#x}: not a vmap address", virt) };
        for off in (0..len).step_by(PAGE as usize) { r.tables.unmap(virt + off); }
        r.va.release(virt, len);
    })
}

/// Is `va` inside the vmalloc region?
pub fn is_vmalloc(va: u64) -> bool {
    let b = memory::slot_base(memory::VMALLOC_SLOT);
    (b..b + SLOT_SIZE).contains(&va)
}

#[derive(Clone, Copy, Debug)]
pub struct RegionStats { pub allocations: usize, pub mapped_bytes: u64, pub free_va: u64 }

pub fn vmalloc_stats() -> RegionStats {
    with_region(&VMALLOC, memory::VMALLOC_SLOT, |r| RegionStats {
        allocations: r.va.used.len(),
        mapped_bytes: r.va.used.values().map(|(l, _)| l).sum(),
        free_va: r.va.free_bytes(),
    })
}

// ---------------- ioremap ----------------

/// Map `size` bytes of device memory at physical `phys` (any address the CPU can
/// reach, above 4 GiB too) with cache type `cache`, and return the virtual address of
/// `phys`. Ranges that are 2 MiB aligned and sized use 2 MiB pages.
///
/// Refused: RAM (mapping RAM with another type than WB would alias the physical map),
/// and a type that conflicts with a live mapping of an overlapping range.
///
/// Aliasing: the bootloader's physical-memory map covers 0..~1 TiB with WB 2 MiB pages,
/// MMIO holes included, so every device range already has a WB alias there. Nothing
/// may access MMIO through it (use the address returned here), and to keep the CPU
/// from speculatively reading device memory through it, the alias pages of the range
/// are switched to UC- when they contain no RAM (UC- is compatible with WC/UC uses,
/// as on Linux). A 2 MiB alias page that also holds RAM is left alone and logged.
pub fn ioremap(phys: u64, size: u64, cache: CacheType) -> Result<u64, &'static str> {
    if size == 0 { return Err("ioremap of 0 bytes"); }
    let start = phys & !(PAGE - 1);
    let end = phys.checked_add(size).ok_or("range overflows")?.next_multiple_of(PAGE);
    if end > max_phys() { return Err("physical address beyond the CPU's address width"); }
    if frame::overlaps_system_ram(start, end) { return Err("ioremap of RAM"); }
    let mut cache = cache.effective();
    let mut adopted = false;
    with_region(&IOREMAP, memory::IOREMAP_SLOT, |r| {
        for (_, (len, a)) in r.va.used.iter() {
            if let Alloc::Io { phys: p, cache: c, .. } = a {
                let (ps, pe) = (*p & !(PAGE - 1), (*p & !(PAGE - 1)) + len);
                if ps < end && start < pe && *c != cache {
                    // As Linux's memtype reservation: a UC- request takes on the
                    // type already there (e.g. a GPU driver mapping its BAR UC-
                    // where the boot framebuffer is mapped WC), and a WC request
                    // settles for UC-. Once only: pieces of different types
                    // under one range stay a conflict.
                    if adopted || !(cache == CacheType::UncachedMinus || cache == CacheType::WriteCombining && *c == CacheType::UncachedMinus) {
                        return Err("range already mapped with another cache type");
                    }
                    adopted = true;
                    cache = *c;
                }
            }
        }
        const HUGE: u64 = 2 << 20;
        let huge = start % HUGE == 0 && (end - start) % HUGE == 0;
        let (step, align) = if huge { (HUGE, HUGE) } else { (PAGE, PAGE) };
        let len = end - start;
        let va = r.va.alloc(len, align).ok_or("ioremap space exhausted")?;
        let flags = pte::PRESENT | pte::WRITABLE | pte::NX | cache.pte_bits(huge);
        for off in (0..len).step_by(step as usize) {
            let res = if huge { r.tables.map_2m(va + off, start + off, flags) } else { r.tables.map_4k(va + off, start + off, flags) };
            if let Err(e) = res {
                for o in (0..off).step_by(step as usize) { r.tables.unmap(va + o); }
                r.va.release(va, len);
                return Err(e);
            }
        }
        r.va.used.insert(va, (len, Alloc::Io { phys: start, cache, page: step }));
        // Firmware memory (ACPI tables, NVS) is memory, not a device: its WB alias stays.
        if !frame::overlaps_ram(start, end) { uncache_physmap_alias(start, end); }
        Ok(va + (phys - start))
    })
}

/// Undo `ioremap`. `virt` is any address inside the mapping (normally what ioremap
/// returned).
pub fn iounmap(virt: u64) {
    with_region(&IOREMAP, memory::IOREMAP_SLOT, |r| {
        let Some((&va, &(len, _))) = r.va.used.range(..=virt).next_back() else { panic!("iounmap of {:#x}: not mapped", virt) };
        assert!(virt < va + len, "iounmap of {:#x}: not mapped", virt);
        let Some((len, Alloc::Io { page, .. })) = r.va.used.remove(&va) else { unreachable!() };
        for off in (0..len).step_by(page as usize) { r.tables.unmap(va + off); }
        r.va.release(va, len);
    })
}

/// (physical start, cache type) of the ioremap mapping containing `virt`.
pub fn ioremap_info(virt: u64) -> Option<(u64, CacheType)> {
    with_region(&IOREMAP, memory::IOREMAP_SLOT, |r| {
        let (&va, (len, a)) = r.va.used.range(..=virt).next_back()?;
        match a { Alloc::Io { phys, cache, .. } if virt < va + len => Some((phys + (virt - va), *cache)), _ => None }
    })
}

pub fn ioremap_stats() -> RegionStats {
    with_region(&IOREMAP, memory::IOREMAP_SLOT, |r| RegionStats {
        allocations: r.va.used.len(),
        mapped_bytes: r.va.used.values().map(|(l, _)| l).sum(),
        free_va: r.va.free_bytes(),
    })
}

fn max_phys() -> u64 {
    let ext = core::arch::x86_64::__cpuid(0x8000_0000).eax;
    let bits = if ext >= 0x8000_0008 { core::arch::x86_64::__cpuid(0x8000_0008).eax & 0xFF } else { 36 };
    1u64 << bits
}

/// Switch the physical-map alias of device range `[start, end)` to UC- (see
/// `ioremap`). Called with IOREMAP held: it owns these attribute bits.
fn uncache_physmap_alias(start: u64, end: u64) {
    let uc_minus = CacheType::UncachedMinus;
    let mut pa = start;
    while pa < end {
        let va = memory::phys_offset() + pa;
        let Some((entry, level)) = memory::kernel_leaf_entry(va) else { pa = (pa & !(PAGE - 1)) + PAGE; continue };
        let page = 1u64 << (12 + 9 * (level - 1));
        let base = pa & !(page - 1);
        let huge = level > 1;
        let pat_bit = if huge { pte::PAT_HUGE } else { pte::PAT_4K };
        let want = (unsafe { *entry } & !(pte::PWT | pte::PCD | pat_bit)) | uc_minus.pte_bits(huge);
        if unsafe { *entry } != want {
            if frame::overlaps_ram(base, base + page) {
                crate::serial_println!("[ioremap] physical-map page {:#x} (+{:#x}) holds RAM and MMIO; its WB alias is kept", base, page);
            } else {
                unsafe { *entry = want };
                crate::tlb::flush_kernel(memory::phys_offset() + base, 1);
            }
        }
        pa = base + page;
    }
}

// ---------------- RAM cache attributes (set_memory_uc/wc/wb) ----------------

/// Give the physical-map alias of RAM `[phys, phys + pages * 4 KiB)` cache type
/// `cache` (Linux's set_memory_uc/set_memory_wc/set_memory_wb on the linear map), for
/// RAM a device reads or writes without snooping: then no WB alias may let the CPU
/// cache it. Huge pages of the physical map in the way are split into 4 KiB pages
/// first (and stay split). Switching away from WB writes back and evicts the lines.
///
/// The frames must belong to the caller; it switches them back to WB before freeing.
pub fn set_physmap_cache(phys: u64, pages: u64, cache: CacheType) -> Result<(), &'static str> {
    if phys % PAGE != 0 { return Err("unaligned"); }
    let cache = cache.effective();
    let off = memory::phys_offset();
    with_region(&IOREMAP, memory::IOREMAP_SLOT, |_| {
        for i in 0..pages {
            let va = off + phys + i * PAGE;
            loop {
                let (entry, level) = memory::kernel_leaf_entry(va).ok_or("not in the physical map")?;
                if level == 1 {
                    let e = unsafe { &mut *entry };
                    *e = (*e & !(pte::PWT | pte::PCD | pte::PAT_4K)) | cache.pte_bits(false);
                    break;
                }
                split_huge(entry, level)?;
            }
        }
        crate::tlb::flush_kernel(off + phys, pages);
        Ok(())
    })?;
    if cache != CacheType::WriteBack {
        // Lines cached through the old WB mapping: write back and drop them.
        let mut a = off + phys;
        while a < off + phys + pages * PAGE {
            unsafe { core::arch::x86_64::_mm_clflush(a as *const u8) };
            a += 64;
        }
        unsafe { core::arch::x86_64::_mm_mfence() };
    }
    Ok(())
}

/// Replace the huge leaf `entry` (level 2: 2 MiB, level 3: 1 GiB) by a table of 512
/// entries one level down that map the same memory with the same attributes.
fn split_huge(entry: *mut u64, level: u32) -> Result<(), &'static str> {
    let e = unsafe { *entry };
    let size = 1u64 << (12 + 9 * (level - 1));
    let child = size >> 9;
    let base = e & pte::ADDR & !(size - 1);
    let pat = e & pte::PAT_HUGE != 0;
    let attrs = e & !(pte::ADDR | pte::HUGE | pte::PAT_HUGE);
    let t = frame::alloc_frame().ok_or("out of memory for page tables")?.as_u64();
    let table = unsafe { &mut *((memory::phys_offset() + t) as *mut [u64; 512]) };
    for (i, slot) in table.iter_mut().enumerate() {
        let pa = base + i as u64 * child;
        *slot = if level == 2 {
            pa | attrs | if pat { pte::PAT_4K } else { 0 }
        } else {
            pa | attrs | pte::HUGE | if pat { pte::PAT_HUGE } else { 0 }
        };
    }
    // Same translations before and after: other CPUs may use either meanwhile.
    unsafe { *entry = t | pte::PRESENT | pte::WRITABLE };
    crate::tlb::flush_kernel_all();
    Ok(())
}
