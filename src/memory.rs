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
//! | 0        | 0x0000_0000_0000_0000    | first GiB: kernel image (0x20_0000..), low 1 MiB, VGA |
//! |          |                          | (bootloader's tables, no USER bit). PML3 entries      |
//! |          |                          | 1..511 = user space, private PML3 per process         |
//! |          |                          | (0x4000_0000..0x80_0000_0000, see process.rs)         |
//! | 2        | 0x0000_0100_0000_0000    | bootloader BootInfo page                              |
//! | 31       | 0x0000_0F80_0000_0000    | bootloader leftover: empty table of its temp. page    |
//! | 256..271 | 0xFFFF_8000_0000_0000    | physical memory map (bootloader, 2 MiB pages, WB).    |
//! |          |                          | It spans 0..the highest E820 address, which on QEMU   |
//! |          |                          | is ~1 TiB (a reserved entry at 0xFD_0000_0000), so it |
//! |          |                          | uses slots 256-258 and covers the PCI holes too.      |
//! | 288      | 0xFFFF_9000_0000_0000    | kernel heap (grows on demand, `allocator.rs`)          |
//! | 320      | 0xFFFF_A000_0000_0000    | vmalloc (`vmm.rs`)                                    |
//! | 384      | 0xFFFF_C000_0000_0000    | ioremap (`vmm.rs`)                                    |
//! | 511      | 0xFFFF_FF80_0000_0000    | boot kernel stack (bootloader; pid 0's stack)         |
//!
//! Every other slot is unused. A process's PML4 is a copy of the kernel's taken at
//! creation (`process::new_address_space`) with only slot 0 replaced, so kernel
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
//! 2. `MEMORY`: user page tables (slot 0 PML3s), COW refcounts (`Memory`)
//! 3. `vmm::IOREMAP`, then `vmm::VMALLOC`: their VA allocators and their regions'
//!    page tables; IOREMAP also owns the attribute bits of the physical-map alias
//! 4. the kernel heap lock (`allocator::ALLOCATOR`), which also owns the heap region's
//!    page tables (it maps new pages itself when it grows)
//! 5. `frame::BUDDY` (innermost: allocates nothing, calls nothing)
//!
//! Consequences: code holding 2 or 3 may use the heap (`Vec`, `BTreeMap`); the heap
//! never allocates from itself or touches vmalloc/ioremap while growing; the frame
//! allocator's metadata lives outside the heap. Driver and DMA code (`dma.rs`,
//! `ata.rs`, `net/`) sits above all of these: `dma_map_user_sg` takes `MEMORY` (to break
//! COW), `dma_alloc_coherent` only the frame allocator.
use alloc::collections::BTreeMap;
use spin::Mutex;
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

/// First virtual address of a PML4 slot (sign-extended).
pub const fn slot_base(slot: usize) -> u64 {
    let a = (slot as u64) << 39;
    if slot >= 256 { a | 0xFFFF_0000_0000_0000 } else { a }
}
pub const SLOT_SIZE: u64 = 1 << 39;

/// Physical addresses of the PML3s pre-allocated for kernel regions (index: slot).
static REGION_L3: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];
const RESERVED_SLOTS: [usize; 3] = [HEAP_SLOT, VMALLOC_SLOT, IOREMAP_SLOT];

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
        if *e & pte::PRESENT != 0 { return Err("page already mapped"); }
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
        x86_64::instructions::tlb::flush(VirtAddr::new(va));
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
    /// Reference counts of user frames shared between address spaces (copy-on-write
    /// after fork). A frame that isn't in the map has exactly one owner.
    shared: BTreeMap<u64, u32>,
}

impl Memory {
    pub fn phys_to_virt(&self, p: PhysAddr) -> VirtAddr { self.phys_offset + p.as_u64() }

    /// Allocate a frame and fill it with zeros.
    pub fn alloc_zeroed_frame(&mut self) -> Option<PhysFrame> {
        let f = self.frames.allocate_frame()?;
        unsafe { core::ptr::write_bytes(self.phys_to_virt(f.start_address()).as_mut_ptr::<u8>(), 0, 4096) };
        Some(f)
    }

    /// Record one more address space mapping `f`.
    pub fn share_frame(&mut self, f: PhysFrame) {
        *self.shared.entry(f.start_address().as_u64()).or_insert(1) += 1;
    }

    /// Is `f` mapped by more than one address space?
    pub fn is_shared(&self, f: PhysFrame) -> bool { self.shared.contains_key(&f.start_address().as_u64()) }

    /// Number of frames currently shared copy-on-write.
    pub fn shared_frames(&self) -> usize { self.shared.len() }

    /// Drop one reference to a user frame; the frame is freed when the last one goes.
    pub fn release_frame(&mut self, f: PhysFrame) {
        let key = f.start_address().as_u64();
        match self.shared.get_mut(&key) {
            Some(n) => {
                *n -= 1;
                if *n <= 1 { self.shared.remove(&key); }
            }
            None => unsafe { self.frames.deallocate_frame(f) },
        }
    }
}

pub static MEMORY: Mutex<Option<Memory>> = Mutex::new(None);
static PHYS_OFFSET: AtomicU64 = AtomicU64::new(0);

/// Bring up physical memory management and the kernel heap: the buddy frame allocator
/// (from the boot memory map), then the heap, then the global `Memory`.
pub fn init(boot_info: &'static bootloader::BootInfo) {
    let phys_offset = VirtAddr::new(boot_info.physical_memory_offset);
    PHYS_OFFSET.store(phys_offset.as_u64(), Ordering::Relaxed);
    unsafe { crate::frame::init(&boot_info.memory_map, phys_offset.as_u64()) };
    MEMORY_KERNEL_L4.store(Cr3::read().0.start_address().as_u64(), Ordering::Relaxed);
    reserve_kernel_slots();
    crate::allocator::init_heap().expect("heap initialization failed");
    *MEMORY.lock() = Some(Memory {
        phys_offset, frames: GlobalFrames, kernel_l4: Cr3::read().0, shared: BTreeMap::new(),
    });
    log_pml4();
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
        let first = addr & !0xFFF;
        let last = (addr + len.max(1) - 1) & !0xFFF;
        (first..=last).step_by(4096).all(|p| mapper.translate_addr(m.phys_offset + p).is_some())
    })
}

/// Run `f` with the global memory manager locked (interrupts off, so no deadlock).
pub fn with<R>(f: impl FnOnce(&mut Memory) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| {
        f(MEMORY.lock().as_mut().expect("memory::install not called"))
    })
}
