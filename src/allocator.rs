//! Kernel heap: a large reserved virtual range of which only the start is mapped at
//! boot; the rest is mapped on demand when an allocation doesn't fit.
//!
//! Allocator design: requests up to 2 KiB are served from per-size free lists
//! (8, 16, ..., 2048 bytes), which is O(1) for alloc and free. Anything larger,
//! or a size class whose list is empty, falls back to a linked-list allocator.
//!
//! Growth: when the linked-list allocator can't satisfy a request, `grow` maps more
//! pages at the top of the heap (2 MiB pages when the frame allocator has 2 MiB blocks,
//! else 4 KiB) and `extend`s the linked-list heap over them. It runs with the heap lock
//! held, so it must not allocate from the heap and takes only the frame allocator's
//! lock, which is below the heap in the memory locking order (memory.rs). The heap
//! region's page tables belong to this lock: nothing else maps in the heap slot.
//! The heap never shrinks.
use alloc::alloc::{GlobalAlloc, Layout};
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicUsize, Ordering};
use crate::frame::{self, Zone};
use crate::memory::{self, pte, RegionTables};

/// The heap's virtual range: its own PML4 slot (see the map in memory.rs).
pub const HEAP_START: usize = memory::slot_base(memory::HEAP_SLOT) as usize;
/// Reserved virtual size: the heap can grow to this (if there's RAM for it).
pub const HEAP_MAX: usize = 64 << 30;
/// Mapped at boot.
pub const HEAP_INITIAL: usize = 16 << 20;
/// Smallest growth step.
const GROW_MIN: usize = 4 << 20;
const HUGE: usize = 2 << 20;

#[global_allocator]
static ALLOCATOR: Locked<FixedSizeBlockAllocator> = Locked::new(FixedSizeBlockAllocator::new());
/// Bytes mapped so far (readable without the lock).
static MAPPED: AtomicUsize = AtomicUsize::new(0);

/// Map the initial part of the heap and hand it to the allocator. Needs the frame
/// allocator and the reserved heap slot (`memory::init` calls this).
pub fn init_heap() -> Result<(), &'static str> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut a = ALLOCATOR.lock();
        let got = map_more(HEAP_START, HEAP_INITIAL);
        if got < HEAP_INITIAL { return Err("no memory for the initial kernel heap"); }
        unsafe { a.init(HEAP_START, got) };
        MAPPED.store(got, Ordering::Relaxed);
        Ok(())
    })
}

/// Map up to `len` bytes (a multiple of 2 MiB) at `va`. Returns the bytes mapped,
/// which can be less when physical memory runs out.
fn map_more(va: usize, len: usize) -> usize {
    let t = RegionTables::for_slot(memory::HEAP_SLOT);
    let flags = pte::PRESENT | pte::WRITABLE | pte::NX;
    let mut done = 0;
    while done < len {
        let v = (va + done) as u64;
        if let Some(p) = frame::alloc_pages(9, Zone::Any) {
            if t.map_2m(v, p.as_u64(), flags).is_err() { frame::free_pages(p, 9); return done; }
            done += HUGE;
            continue;
        }
        // No 2 MiB block left: fill this 2 MiB with single frames.
        for off in (0..HUGE as u64).step_by(4096) {
            let Some(f) = frame::alloc_frame() else {
                // Give back this partial 2 MiB chunk.
                for o in (0..off).step_by(4096) {
                    if let Some((pa, _)) = t.unmap(v + o) { frame::free_frame(x86_64::PhysAddr::new(pa)); }
                }
                return done;
            };
            if t.map_4k(v + off, f.as_u64(), flags).is_err() { frame::free_frame(f); return done; }
        }
        done += HUGE;
    }
    done
}

/// SpinLock wrapper so we can implement the foreign GlobalAlloc trait on it.
pub struct Locked<A> { inner: crate::sync::SpinLock<A> }

impl<A> Locked<A> {
    pub const fn new(inner: A) -> Self { Locked { inner: crate::sync::SpinLock::new(inner) } }
    pub fn lock(&self) -> crate::sync::SpinLockGuard<'_, A> { self.inner.lock() }
}

/// Sizes must be powers of two: each block is also aligned to its own size.
const BLOCK_SIZES: &[usize] = &[8, 16, 32, 64, 128, 256, 512, 1024, 2048];

struct ListNode { next: Option<&'static mut ListNode> }

pub struct FixedSizeBlockAllocator {
    list_heads: [Option<&'static mut ListNode>; BLOCK_SIZES.len()],
    fallback: linked_list_allocator::Heap,
    grows: usize,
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
            grows: 0,
        }
    }

    /// # Safety
    /// The range must be mapped, unused, and this must be called only once.
    pub unsafe fn init(&mut self, heap_start: usize, heap_size: usize) {
        unsafe { self.fallback.init(heap_start as *mut u8, heap_size) };
    }

    fn fallback_alloc(&mut self, layout: Layout) -> *mut u8 {
        if let Ok(p) = self.fallback.allocate_first_fit(layout) { return p.as_ptr(); }
        if !self.grow(layout) { return ptr::null_mut(); }
        match self.fallback.allocate_first_fit(layout) {
            Ok(ptr) => ptr.as_ptr(),
            Err(_) => ptr::null_mut(),
        }
    }

    /// Map more memory at the top of the heap, enough for `layout` (at least
    /// `GROW_MIN`, or a quarter of the heap so growth stays rare as it gets big).
    /// Called with the heap lock held: no heap allocation in here.
    fn grow(&mut self, layout: Layout) -> bool {
        let mapped = MAPPED.load(Ordering::Relaxed);
        let need = layout.size() + layout.align() + 4096;
        let want = need.max(GROW_MIN).max(mapped / 4).next_multiple_of(HUGE).min(HEAP_MAX - mapped);
        if want < need { return false; }
        let got = map_more(HEAP_START + mapped, want);
        if got == 0 { return false; }
        unsafe { self.fallback.extend(got) };
        MAPPED.store(mapped + got, Ordering::Relaxed);
        self.grows += 1;
        got >= need
    }

    /// Bytes still free in the fallback region (doesn't count cached small blocks).
    pub fn free_bytes(&self) -> usize { self.fallback.free() }
}

// Both entry points run with interrupts disabled, so an interrupt handler that
// allocates can never spin on a lock its own CPU holds.
unsafe impl GlobalAlloc for Locked<FixedSizeBlockAllocator> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe { self.alloc_locked(layout) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe { self.dealloc_locked(ptr, layout) })
    }
}

impl Locked<FixedSizeBlockAllocator> {
    unsafe fn alloc_locked(&self, layout: Layout) -> *mut u8 {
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

    unsafe fn dealloc_locked(&self, ptr: *mut u8, layout: Layout) {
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

/// Bytes of heap currently mapped.
pub fn heap_size() -> usize { MAPPED.load(Ordering::Relaxed) }

/// Free bytes in the mapped part of the heap (not counting cached small blocks).
pub fn heap_free_bytes() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| ALLOCATOR.lock().free_bytes())
}

/// How many times the heap has grown.
pub fn heap_grows() -> usize { x86_64::instructions::interrupts::without_interrupts(|| ALLOCATOR.lock().grows) }
