//! Paging + physical memory.
//!
//! The bootloader maps *all* physical RAM at `PHYS_OFFSET`, so physical address `p`
//! is reachable at `PHYS_OFFSET + p`. That's how we read/modify page tables and
//! fill frames that belong to other address spaces.
//!
//! ## Kernel virtual address map (PML4 slots, 512 GiB each)
//!
//! | slot     | virtual address          | use                                                   |
//! |----------|--------------------------|-------------------------------------------------------|
//! | 0..255   | 0x0000_0000_0000_0000    | user space only (128 TiB, see process.rs): a process's |
//! |          |                          | PML3s here are private and made on demand. The        |
//! |          |                          | kernel's own PML4[0] is emptied at boot (it only held |
//! |          |                          | the bootloader's identity-mapped trampoline + GDT).   |
//! | 256..271 | 0xFFFF_8000_0000_0000    | physical memory map (bootloader, 2 MiB pages, WB).    |
//! |          |                          | It spans 0..max(highest memory-map address, 4 GiB);   |
//! |          |                          | ioremap handles anything above that.                  |
//! | 288      | 0xFFFF_9000_0000_0000    | kernel heap (grows on demand, `allocator.rs`)          |
//! | 320      | 0xFFFF_A000_0000_0000    | vmalloc (`vmm.rs`)                                    |
//! | 384      | 0xFFFF_C000_0000_0000    | ioremap (`vmm.rs`); the framebuffer console's WC map  |
//! | 448      | 0xFFFF_E000_0000_0000    | bootloader: BootInfo + memory map (kept)              |
//! | 449      | 0xFFFF_E080_0000_0000    | bootloader: framebuffer (emptied once the console has |
//! |          |                          | its own WC mapping)                                   |
//! | 450      | 0xFFFF_E100_0000_0000    | bootloader: ramdisk                                   |
//! | 451..459 | 0xFFFF_E180_0000_0000    | bootloader "dynamic" range (expected to stay empty)   |
//! | 511      | 0xFFFF_FF80_0000_0000    | boot kernel stack (guard page + 512 KiB; pid 0's)     |
//! |          | 0xFFFF_FFFF_8000_0000    | kernel image (linked here, code-model=kernel)         |
//!
//! `check_pml4` verifies this at boot: any other slot in use is a panic.
//!
//! Every other slot is unused. A process's PML4 is a copy of the kernel's taken at
//! creation (`process::new_address_space`) with the lower half left empty, so kernel
//! regions must have their PML3 present *before* the first process exists. The
//! heap, vmalloc and ioremap slots therefore get an (empty) PML3 at boot
//! (`reserve_kernel_slots`): every address space then shares those PML3s, and later
//! mappings in them are visible everywhere without touching any process's PML4.
//! (The alternative, propagating new PML4 entries into every live address space, needs
//! a list of all PML4s and a lock against fork; pre-allocating costs 3 frames.)
//! The kernel's PML4 is never written after boot.
//!
//! ## Locking order (memory subsystem)
//!
//! Take these only in this order (a lock lower in the list never calls up into a lock
//! above it). All are spin locks taken with interrupts disabled.
//!
//! 1. `process::SCHED` (not memory, but `brk`/`mmap` hold it while calling into 2)
//! 2. `MEMORY`: user page tables (lower-half PML3s); the per-frame refcounts it changes
//!    are atomics in `page::Page` (see page.rs)
//! 3. `vmm::IOREMAP`, then `vmm::VMALLOC`: their VA allocators and their regions'
//!    page tables; IOREMAP also owns the attribute bits of the physical-map alias
//! 4. the kernel heap lock (`allocator::ALLOCATOR`), which also owns the heap region's
//!    page tables (it maps new pages itself when it grows)
//! 5. `frame::BUDDY` (innermost: allocates nothing, calls nothing)
//!
//! Consequences: code holding 2 or 3 may use the heap (`Vec`, `BTreeMap`); the heap
//! never allocates from itself or touches vmalloc/ioremap while growing; the frame
//! allocator's metadata lives outside the heap. Driver and DMA code (`dma.rs`,
//! `drivers/`, `net/`) sits above all of these: `dma_map_user_sg` takes `MEMORY` (to break
//! COW), `dma_alloc_coherent` only the frame allocator.
use crate::sync::SpinLock;
use x86_64::registers::control::Cr3;
use core::sync::atomic::{AtomicU64, Ordering};
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, OffsetPageTable, PageTable, PageTableFlags, PhysFrame, Size4KiB, Translate,
};
use x86_64::{PhysAddr, VirtAddr};

/// A mapper over an arbitrary level-4 table (active or not).
///
/// # Safety
/// `l4` must be a valid level-4 page table frame.
pub unsafe fn mapper_for(l4: PhysFrame, physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    let virt = physical_memory_offset + l4.start_address().as_u64();
    unsafe { OffsetPageTable::new(&mut *virt.as_mut_ptr::<PageTable>(), physical_memory_offset) }
}

/// Adapter that lets the `x86_64` crate's mappers take frames from the global buddy
/// allocator (`crate::frame`). Zero-sized: every `Memory` (and anyone else) can use it.
#[derive(Clone, Copy, Default)]
pub struct GlobalFrames;

impl GlobalFrames {
    /// RAM managed by the frame allocator, in bytes.
    pub fn usable_bytes(&self) -> u64 { crate::frame::stats().total_frames * 4096 }
    /// Frames currently allocated.
    pub fn in_use(&self) -> u64 { let s = crate::frame::stats(); s.total_frames - s.free_frames }
}

unsafe impl FrameAllocator<Size4KiB> for GlobalFrames {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        crate::frame::alloc_frame().map(PhysFrame::containing_address)
    }
}

impl FrameDeallocator<Size4KiB> for GlobalFrames {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame) { crate::frame::free_frame(frame.start_address()) }
}

pub const PHYSMAP_SLOTS: core::ops::Range<usize> = 256..272;
pub const HEAP_SLOT: usize = 288;
pub const VMALLOC_SLOT: usize = 320;
pub const IOREMAP_SLOT: usize = 384;
/// Linux's `struct page` array, for the amdgpu port (src/kc/linux.rs).
pub const LINUX_VMEMMAP_SLOT: usize = 416;

/// First virtual address of a PML4 slot (sign-extended).
pub const fn slot_base(slot: usize) -> u64 {
    let a = (slot as u64) << 39;
    if slot >= 256 { a | 0xFFFF_0000_0000_0000 } else { a }
}
pub const SLOT_SIZE: u64 = 1 << 39;

/// Physical addresses of the PML3s pre-allocated for kernel regions (index: slot).
static REGION_L3: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
const RESERVED_SLOTS: [usize; 4] = [HEAP_SLOT, VMALLOC_SLOT, IOREMAP_SLOT, LINUX_VMEMMAP_SLOT];

/// Give the heap, vmalloc and ioremap slots an empty PML3 in the kernel's PML4 (see the
/// module docs for why this must happen before any process exists).
fn reserve_kernel_slots() {
    let l4 = unsafe { &mut *((phys_offset() + Cr3::read().0.start_address().as_u64()) as *mut PageTable) };
    for (i, &slot) in RESERVED_SLOTS.iter().enumerate() {
        assert!(l4[slot].is_unused(), "PML4 slot {} is already in use", slot);
        let l3 = crate::frame::alloc_frame().expect("no frame for a kernel PML3");
        unsafe { core::ptr::write_bytes((phys_offset() + l3.as_u64()) as *mut u8, 0, 4096) };
        l4[slot].set_addr(l3, PageTableFlags::PRESENT | PageTableFlags::WRITABLE);
        REGION_L3[i].store(l3.as_u64(), Ordering::Relaxed);
    }
}

/// Page tables of one kernel region (a PML4 slot whose PML3 was reserved at boot).
/// Whoever owns the region's lock owns these tables; nothing else writes them.
/// Entries are raw `u64`s so callers can set any bit (PAT bits included).
#[derive(Clone, Copy)]
pub struct RegionTables { l3: u64, base: u64 }

pub mod pte {
    pub const PRESENT: u64 = 1 << 0;
    pub const WRITABLE: u64 = 1 << 1;
    pub const USER: u64 = 1 << 2;
    pub const PWT: u64 = 1 << 3;
    pub const PCD: u64 = 1 << 4;
    pub const HUGE: u64 = 1 << 7;
    /// PAT bit of a 4 KiB PTE (same position as HUGE in higher levels).
    pub const PAT_4K: u64 = 1 << 7;
    /// PAT bit of a 2 MiB / 1 GiB entry.
    pub const PAT_HUGE: u64 = 1 << 12;
    pub const GLOBAL: u64 = 1 << 8;
    pub const NX: u64 = 1 << 63;
    pub const ADDR: u64 = 0x000F_FFFF_FFFF_F000;
}

fn raw_table(phys: u64) -> &'static mut [u64; 512] { unsafe { &mut *((phys_offset() + phys) as *mut [u64; 512]) } }

impl RegionTables {
    pub fn for_slot(slot: usize) -> RegionTables {
        let i = RESERVED_SLOTS.iter().position(|&s| s == slot).expect("not a reserved kernel slot");
        let l3 = REGION_L3[i].load(Ordering::Relaxed);
        assert!(l3 != 0, "memory::init has not run");
        RegionTables { l3, base: slot_base(slot) }
    }

    fn idx(&self, va: u64, level: u32) -> usize {
        debug_assert!(va >= self.base && va < self.base + SLOT_SIZE);
        ((va >> (12 + 9 * (level - 1))) & 511) as usize
    }

    /// Table below `e`, allocating an empty one if `create`.
    fn next(e: &mut u64, create: bool) -> Result<Option<u64>, &'static str> {
        if *e & pte::PRESENT != 0 {
            if *e & pte::HUGE != 0 { return Err("a huge page is in the way"); }
            return Ok(Some(*e & pte::ADDR));
        }
        if !create { return Ok(None); }
        let f = crate::frame::alloc_frame().ok_or("out of memory for page tables")?.as_u64();
        raw_table(f).fill(0);
        *e = f | pte::PRESENT | pte::WRITABLE;
        Ok(Some(f))
    }

    /// Map one 4 KiB page. `flags` must include PRESENT.
    pub fn map_4k(&self, va: u64, pa: u64, flags: u64) -> Result<(), &'static str> {
        let l2 = Self::next(&mut raw_table(self.l3)[self.idx(va, 3)], true)?.unwrap();
        let l1 = Self::next(&mut raw_table(l2)[self.idx(va, 2)], true)?.unwrap();
        let e = &mut raw_table(l1)[self.idx(va, 1)];
        if *e & pte::PRESENT != 0 { return Err("page already mapped"); }
        *e = (pa & pte::ADDR) | flags;
        Ok(())
    }

    /// Map one 2 MiB page (`va`, `pa` 2 MiB aligned). `flags` must include PRESENT;
    /// HUGE is added.
    pub fn map_2m(&self, va: u64, pa: u64, flags: u64) -> Result<(), &'static str> {
        let l2 = Self::next(&mut raw_table(self.l3)[self.idx(va, 3)], true)?.unwrap();
        let e = &mut raw_table(l2)[self.idx(va, 2)];
        if *e & pte::PRESENT != 0 {
            // A page table left behind by earlier 4 KiB mappings (`unmap` keeps them)
            // is in the way only if something in it is still mapped.
            if *e & pte::HUGE != 0 { return Err("page already mapped"); }
            let l1 = *e & pte::ADDR;
            if raw_table(l1).iter().any(|&x| x & pte::PRESENT != 0) { return Err("page already mapped"); }
            *e = 0;
            crate::tlb::flush_kernel_all(); // paging-structure caches may hold the old L1
            crate::frame::free_frame(x86_64::PhysAddr::new(l1));
        }
        *e = (pa & pte::ADDR & !0x1F_FFFF) | flags | pte::HUGE;
        Ok(())
    }

    /// Unmap the page containing `va` (4 KiB or 2 MiB) and flush it from the TLB.
    /// Returns (physical address, page size). Emptied page tables are kept: they are
    /// reused when the VA allocator hands the range out again.
    pub fn unmap(&self, va: u64) -> Option<(u64, u64)> {
        let l2 = Self::next(&mut raw_table(self.l3)[self.idx(va, 3)], false).ok()??;
        let e2 = &mut raw_table(l2)[self.idx(va, 2)];
        if *e2 & pte::PRESENT == 0 { return None; }
        let r = if *e2 & pte::HUGE != 0 {
            let pa = *e2 & pte::ADDR & !0x1F_FFFF;
            *e2 = 0;
            (pa, 2 << 20)
        } else {
            let e1 = &mut raw_table(*e2 & pte::ADDR)[self.idx(va, 1)];
            if *e1 & pte::PRESENT == 0 { return None; }
            let pa = *e1 & pte::ADDR;
            *e1 = 0;
            (pa, 4096)
        };
        crate::tlb::flush_kernel(va, 1); // every CPU: kernel mappings are shared
        Some(r)
    }
}

/// Walk any 4-level table: virtual address -> (physical address, raw leaf entry).
/// Handles 1 GiB and 2 MiB pages.
pub fn walk(l4: PhysFrame, va: u64) -> Option<(u64, u64)> {
    let mut table = l4.start_address().as_u64();
    for level in (1..=4u32).rev() {
        let shift = 12 + 9 * (level - 1);
        let e = raw_table(table)[((va >> shift) & 511) as usize];
        if e & pte::PRESENT == 0 { return None; }
        if level == 1 || (level <= 3 && e & pte::HUGE != 0) {
            let mask = (1u64 << shift) - 1;
            return Some(((e & pte::ADDR & !mask) | (va & mask), e));
        }
        table = e & pte::ADDR;
    }
    None
}

/// Physical address behind a kernel virtual address (kernel PML4; higher-half regions
/// and the kernel image look the same in every address space).
pub fn kernel_virt_to_phys(va: u64) -> Option<u64> {
    let l4 = MEMORY_KERNEL_L4.load(Ordering::Relaxed);
    walk(PhysFrame::containing_address(PhysAddr::new(l4)), va).map(|(pa, _)| pa)
}
static MEMORY_KERNEL_L4: AtomicU64 = AtomicU64::new(0);

/// The leaf entry mapping kernel virtual address `va` in the kernel's tables, and its
/// level (1 = 4 KiB, 2 = 2 MiB, 3 = 1 GiB). The caller must own whatever lock covers
/// that region before writing through the pointer.
pub fn kernel_leaf_entry(va: u64) -> Option<(*mut u64, u32)> {
    let mut table = MEMORY_KERNEL_L4.load(Ordering::Relaxed);
    for level in (1..=4u32).rev() {
        let e = &mut raw_table(table)[((va >> (12 + 9 * (level - 1))) & 511) as usize];
        if *e & pte::PRESENT == 0 { return None; }
        if level == 1 || (level <= 3 && *e & pte::HUGE != 0) { return Some((e as *mut u64, level)); }
        table = *e & pte::ADDR;
    }
    None
}

/// Global memory state, available once the heap is up.
pub struct Memory {
    pub phys_offset: VirtAddr,
    pub frames: GlobalFrames,
    /// The kernel's own level-4 table (the one the bootloader set up).
    pub kernel_l4: PhysFrame,
}

impl Memory {
    pub fn phys_to_virt(&self, p: PhysAddr) -> VirtAddr { self.phys_offset + p.as_u64() }

    /// Allocate a frame and fill it with zeros.
    pub fn alloc_zeroed_frame(&mut self) -> Option<PhysFrame> {
        let f = self.frames.allocate_frame()?;
        unsafe { core::ptr::write_bytes(self.phys_to_virt(f.start_address()).as_mut_ptr::<u8>(), 0, 4096) };
        Some(f)
    }

    /// A zeroed frame for anonymous user memory: one reference, one mapping (the PTE the
    /// caller is about to write).
    pub fn alloc_anon_frame(&mut self) -> Option<PhysFrame> {
        let f = self.alloc_zeroed_frame()?;
        let p = crate::page::page(f.start_address());
        p.set(crate::page::PG_ANON);
        p.mapcount.store(1, Ordering::Relaxed);
        Some(f)
    }

    /// Record one more address space mapping `f` (fork's copy-on-write sharing). The
    /// reference lives in the frame's `page::Page` refcount.
    pub fn share_frame(&mut self, f: PhysFrame) {
        let p = crate::page::page(f.start_address());
        crate::page::get_page(f.start_address());
        p.mapcount.fetch_add(1, Ordering::Relaxed);
        if p.test(crate::page::PG_ANON) { p.set(crate::page::PG_COW); }
    }

    /// Is `f` mapped by more than one address space (or otherwise referenced)?
    pub fn is_shared(&self, f: PhysFrame) -> bool { crate::page::page(f.start_address()).count() > 1 }

    /// Number of frames currently shared copy-on-write (walks the frame array).
    pub fn shared_frames(&self) -> usize { crate::page::count_flagged(crate::page::PG_COW) as usize }

    /// Drop one mapping's reference to a user frame; it is freed when the last one goes.
    pub fn release_frame(&mut self, f: PhysFrame) {
        let p = crate::page::page(f.start_address());
        let _ = p.mapcount.try_update(Ordering::Relaxed, Ordering::Relaxed, |m| m.checked_sub(1));
        if crate::page::put_page(f.start_address()) == 1 { p.clear(crate::page::PG_COW); }
    }
}

pub static MEMORY: SpinLock<Option<Memory>> = SpinLock::new(None);
static PHYS_OFFSET: AtomicU64 = AtomicU64::new(0);

/// Bring up physical memory management and the kernel heap: the buddy frame allocator
/// (from the boot memory map), then the heap, then the global `Memory`.
pub fn init(boot_info: &'static bootloader_api::BootInfo) {
    let h = crate::boot::take(boot_info);
    let phys_offset = VirtAddr::new(crate::boot::PHYS_OFFSET);
    PHYS_OFFSET.store(phys_offset.as_u64(), Ordering::Relaxed);
    unsafe { crate::frame::init(h.memory_regions, phys_offset.as_u64()) };
    MEMORY_KERNEL_L4.store(Cr3::read().0.start_address().as_u64(), Ordering::Relaxed);
    drop_low_identity_maps();
    check_pml4();
    reserve_kernel_slots();
    crate::allocator::init_heap().expect("heap initialization failed");
    *MEMORY.lock() = Some(Memory {
        phys_offset, frames: GlobalFrames, kernel_l4: Cr3::read().0,
    });
    log_pml4();
}

/// The bootloader identity-maps its context-switch page and its GDT in PML4[0] (at
/// whatever physical address they had, possibly inside the user range). Neither is
/// needed once we run on our own GDT (`gdt::init`, which must run first), and PML4[0]
/// must be free for user space, so unhook it. The tables themselves are bootloader
/// memory and stay reserved.
fn drop_low_identity_maps() {
    let l4 = unsafe { &mut *((phys_offset() + Cr3::read().0.start_address().as_u64()) as *mut PageTable) };
    let gdtr = x86_64::instructions::tables::sgdt();
    assert!(gdtr.base.as_u64() >= crate::boot::KERNEL_BASE, "gdt::init must run before memory::init");
    if !l4[0].is_unused() {
        l4[0].set_unused();
        x86_64::instructions::tlb::flush_all();
    }
}

/// Panic if the boot page table uses a PML4 slot outside the documented map.
fn check_pml4() {
    use crate::boot::*;
    let l4 = unsafe { &*((phys_offset() + Cr3::read().0.start_address().as_u64()) as *const PageTable) };
    for (i, e) in l4.iter().enumerate() {
        if e.is_unused() { continue; }
        let ok = PHYSMAP_SLOTS.contains(&i) || i == BOOT_INFO_SLOT || i == BOOT_FB_SLOT || i == RAMDISK_SLOT || i == 511;
        assert!(ok, "bootloader mapped something in PML4 slot {} (not in the slot map)", i);
    }
}

/// Unmap a whole PML4 slot of the kernel's table (e.g. the bootloader's framebuffer
/// mapping once nothing uses it). Must happen before the first process copies the PML4.
pub fn clear_kernel_slot(slot: usize) {
    let l4 = unsafe { &mut *((phys_offset() + Cr3::read().0.start_address().as_u64()) as *mut PageTable) };
    l4[slot].set_unused();
    crate::tlb::flush_kernel_all();
}

/// Log which PML4 slots the kernel's page table uses.
pub fn log_pml4() {
    let l4 = unsafe { &*((phys_offset() + Cr3::read().0.start_address().as_u64()) as *const PageTable) };
    for (i, e) in l4.iter().enumerate() {
        if e.is_unused() { continue; }
        let va = if i >= 256 { 0xFFFF_0000_0000_0000u64 | (i as u64) << 39 } else { (i as u64) << 39 };
        crate::serial_println!("[mem] PML4[{:3}] {:#018x} -> {:#x} {:?}", i, va, e.addr().as_u64(), e.flags());
    }
}

/// Where the bootloader mapped physical memory (valid once `install` ran).
pub fn phys_offset() -> u64 { PHYS_OFFSET.load(Ordering::Relaxed) }

/// Is every byte of `[addr, addr+len)` reachable through the physical-memory map?
/// (The bootloader only maps up to the highest address in its E820 map.)
pub fn phys_range_mapped(addr: u64, len: u64) -> bool {
    with(|m| {
        let mapper = unsafe { mapper_for(m.kernel_l4, m.phys_offset) };
        // addr comes from firmware tables: a range past the end of the address space
        // is simply not mapped.
        let Some(end) = addr.checked_add(len.max(1) - 1) else { return false };
        let first = addr & !0xFFF;
        let last = end & !0xFFF;
        (first..=last).step_by(4096).all(|p| mapper.translate_addr(m.phys_offset + p).is_some())
    })
}

/// Run `f` with the global memory manager locked (interrupts off, so no deadlock).
pub fn with<R>(f: impl FnOnce(&mut Memory) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| {
        f(MEMORY.lock().as_mut().expect("memory::install not called"))
    })
}
