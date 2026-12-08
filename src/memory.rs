//! Paging + physical memory.
//!
//! The bootloader maps *all* physical RAM at `PHYS_OFFSET`, so physical address `p`
//! is reachable at `PHYS_OFFSET + p`. That's how we read/modify page tables and
//! fill frames that belong to other address spaces.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use bootloader::bootinfo::{MemoryMap, MemoryRegionType};
use spin::Mutex;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, OffsetPageTable, PageTable, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// Build a mapper over the currently active 4-level page table.
///
/// # Safety
/// `physical_memory_offset` must be where the bootloader mapped all physical memory,
/// and the caller must not create aliasing mappers.
pub unsafe fn init(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    unsafe { mapper_for(Cr3::read().0, physical_memory_offset) }
}

/// A mapper over an arbitrary level-4 table (active or not).
///
/// # Safety
/// `l4` must be a valid level-4 page table frame.
pub unsafe fn mapper_for(l4: PhysFrame, physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    let virt = physical_memory_offset + l4.start_address().as_u64();
    unsafe { OffsetPageTable::new(&mut *virt.as_mut_ptr::<PageTable>(), physical_memory_offset) }
}

/// Physical frame allocator: walks the bootloader's memory map once, and recycles
/// freed frames through a free list.
pub struct BootInfoFrameAllocator {
    memory_map: &'static MemoryMap,
    region: usize,
    next_addr: u64,
    free: Vec<PhysFrame>,
    pub allocated: u64,
    pub freed: u64,
}

impl BootInfoFrameAllocator {
    /// # Safety
    /// Every region marked `Usable` in the map must really be unused.
    pub unsafe fn init(memory_map: &'static MemoryMap) -> Self {
        BootInfoFrameAllocator { memory_map, region: 0, next_addr: 0, free: Vec::new(), allocated: 0, freed: 0 }
    }

    /// Total usable RAM in bytes, according to the bootloader.
    pub fn usable_bytes(&self) -> u64 {
        self.memory_map
            .iter()
            .filter(|r| r.region_type == MemoryRegionType::Usable)
            .map(|r| r.range.end_addr() - r.range.start_addr())
            .sum()
    }

    /// Frames currently handed out and not yet returned.
    pub fn in_use(&self) -> u64 { self.allocated - self.freed }
}

unsafe impl FrameAllocator<Size4KiB> for BootInfoFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame> {
        if let Some(f) = self.free.pop() {
            self.allocated += 1;
            return Some(f);
        }
        while self.region < self.memory_map.len() {
            let r = &self.memory_map[self.region];
            if r.region_type == MemoryRegionType::Usable {
                let addr = self.next_addr.max(r.range.start_addr());
                if addr + 4096 <= r.range.end_addr() {
                    self.next_addr = addr + 4096;
                    self.allocated += 1;
                    return Some(PhysFrame::containing_address(PhysAddr::new(addr)));
                }
            }
            self.region += 1;
        }
        None
    }
}

impl FrameDeallocator<Size4KiB> for BootInfoFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame) {
        self.freed += 1;
        self.free.push(frame);
    }
}

/// Global memory state, available once the heap is up.
pub struct Memory {
    pub phys_offset: VirtAddr,
    pub frames: BootInfoFrameAllocator,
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

/// Hand the frame allocator over to the global memory manager.
pub fn install(phys_offset: VirtAddr, frames: BootInfoFrameAllocator) {
    *MEMORY.lock() = Some(Memory { phys_offset, frames, kernel_l4: Cr3::read().0, shared: BTreeMap::new() });
}

/// Run `f` with the global memory manager locked (interrupts off, so no deadlock).
pub fn with<R>(f: impl FnOnce(&mut Memory) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| {
        f(MEMORY.lock().as_mut().expect("memory::install not called"))
    })
}
