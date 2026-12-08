//! Kernel heap: map a virtual range to physical frames, then put an allocator on it.
//!
//! Allocator design: requests up to 2 KiB are served from per-size free lists
//! (8, 16, ..., 2048 bytes), which is O(1) for alloc and free. Anything larger,
//! or a size class whose list is empty, falls back to a linked-list allocator.
use alloc::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use x86_64::structures::paging::{
    mapper::MapToError, FrameAllocator, Mapper, Page, PageTableFlags, Size4KiB,
};
use x86_64::VirtAddr;

pub const HEAP_START: usize = 0x_4444_4444_0000;
pub const HEAP_SIZE: usize = 64 * 1024 * 1024; // 64 MiB (kernel stacks, files, executables being loaded)

#[global_allocator]
static ALLOCATOR: Locked<FixedSizeBlockAllocator> = Locked::new(FixedSizeBlockAllocator::new());

/// Map the heap's pages to fresh physical frames and hand the region to the allocator.
pub fn init_heap(
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), MapToError<Size4KiB>> {
    let start = VirtAddr::new(HEAP_START as u64);
    let end = start + HEAP_SIZE as u64 - 1u64;
    let pages = Page::range_inclusive(Page::containing_address(start), Page::containing_address(end));

    for page in pages {
        let frame = frame_allocator.allocate_frame().ok_or(MapToError::FrameAllocationFailed)?;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        unsafe { mapper.map_to(page, frame, flags, frame_allocator)?.flush() };
    }

    unsafe { ALLOCATOR.lock().init(HEAP_START, HEAP_SIZE) };
    Ok(())
}

/// spin::Mutex wrapper so we can implement the foreign GlobalAlloc trait on it.
pub struct Locked<A> { inner: spin::Mutex<A> }

impl<A> Locked<A> {
    pub const fn new(inner: A) -> Self { Locked { inner: spin::Mutex::new(inner) } }
    pub fn lock(&self) -> spin::MutexGuard<'_, A> { self.inner.lock() }
}

/// Sizes must be powers of two: each block is also aligned to its own size.
const BLOCK_SIZES: &[usize] = &[8, 16, 32, 64, 128, 256, 512, 1024, 2048];

struct ListNode { next: Option<&'static mut ListNode> }

pub struct FixedSizeBlockAllocator {
    list_heads: [Option<&'static mut ListNode>; BLOCK_SIZES.len()],
    fallback: linked_list_allocator::Heap,
}

fn list_index(layout: &Layout) -> Option<usize> {
    let required = layout.size().max(layout.align());
    BLOCK_SIZES.iter().position(|&s| s >= required)
}

impl FixedSizeBlockAllocator {
    pub const fn new() -> Self {
        const EMPTY: Option<&'static mut ListNode> = None;
        FixedSizeBlockAllocator {
            list_heads: [EMPTY; BLOCK_SIZES.len()],
            fallback: linked_list_allocator::Heap::empty(),
        }
    }

    /// # Safety
    /// The range must be mapped, unused, and this must be called only once.
    pub unsafe fn init(&mut self, heap_start: usize, heap_size: usize) {
        unsafe { self.fallback.init(heap_start as *mut u8, heap_size) };
    }

    fn fallback_alloc(&mut self, layout: Layout) -> *mut u8 {
        match self.fallback.allocate_first_fit(layout) {
            Ok(ptr) => ptr.as_ptr(),
            Err(_) => ptr::null_mut(),
        }
    }

    /// Bytes still free in the fallback region (doesn't count cached small blocks).
    pub fn free_bytes(&self) -> usize { self.fallback.free() }
}

unsafe impl GlobalAlloc for Locked<FixedSizeBlockAllocator> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut a = self.lock();
        match list_index(&layout) {
            Some(i) => match a.list_heads[i].take() {
                Some(node) => {
                    a.list_heads[i] = node.next.take();
                    node as *mut ListNode as *mut u8
                }
                None => {
                    // List empty: carve a new block of exactly this size class.
                    let size = BLOCK_SIZES[i];
                    a.fallback_alloc(Layout::from_size_align(size, size).unwrap())
                }
            },
            None => a.fallback_alloc(layout),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let mut a = self.lock();
        match list_index(&layout) {
            Some(i) => {
                // Push the block onto its size class's free list (reused, never merged back).
                let node = ListNode { next: a.list_heads[i].take() };
                let node_ptr = ptr as *mut ListNode;
                unsafe {
                    node_ptr.write(node);
                    a.list_heads[i] = Some(&mut *node_ptr);
                }
            }
            None => unsafe { a.fallback.deallocate(NonNull::new(ptr).unwrap(), layout) },
        }
    }
}

pub fn heap_free_bytes() -> usize { ALLOCATOR.lock().free_bytes() }
