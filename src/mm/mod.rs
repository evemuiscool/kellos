//! User address spaces: VMAs, demand paging, file and device mappings.
//!
//! A process's memory is an `Mm`: its page tables (`l4`) plus a list of virtual memory
//! areas (`Vma`s) saying what *should* be at each address. Page tables are only a cache
//! of that: pages are filled in when first touched (`fault.rs`), from
//!
//! - nothing (anonymous memory: a zeroed frame, private to the process),
//! - the page cache (file mappings, and MAP_SHARED|MAP_ANONYMOUS memory, which is an
//!   unnamed page-cache object so fork children see the same pages),
//! - a driver (`VmOps::fault`), or a fixed physical range (`remap_pfn_range`: device
//!   memory such as a framebuffer, or DMA buffers).
//!
//! ## Private and shared
//!
//! A MAP_PRIVATE file page is mapped read-only (with the `COW` bit if the VMA is
//! writable); the first write copies it into an anonymous frame. fork() shares private
//! pages copy-on-write. A MAP_SHARED page is the page-cache page itself, in every
//! process that maps it: the first write to it goes through `page_mkwrite` (storage is
//! allocated, so ENOSPC is a SIGBUS at the write and not data lost later, and the page is
//! marked dirty); after that the CPU's DIRTY bit in the entry records further writes,
//! and `harvest_dirty` moves those bits to the page cache before writeback (msync,
//! fsync, sync, the flusher) and when the entry is unmapped.
//!
//! Mapped page-cache pages hold a reference and count in `mapcount`, so reclaim leaves
//! them alone (see pagecache.rs). Private anonymous pages (including private copies of
//! file pages) can be swapped out when RAM runs short, leaving a swap entry in the page
//! table (swap.rs); VM_LOCKED (mlock) areas never are. Truncating a file unmaps the pages past the new end
//! from every address space (`unmap_mapping_range`): touching them afterwards is SIGBUS.
//!
//! ## Locking
//!
//! `Mm::vm` (a sleeping lock, Linux's mmap_lock) protects the VMA list and is held across
//! a whole fault, including the I/O to read the page in. It comes after `Inode::lock` and
//! before `AddressSpace::wb_lock` and page locks (sync/mod.rs). The page tables are
//! changed under `memory::MEMORY` (a spinlock, taken inside `vm`). Code holding `vm` never
//! touches user memory (that could fault and take `vm` again) and never drops a `Vma`
//! (dropping its file may do I/O and take an inode lock): removed VMAs are handed back
//! to the caller, which drops them after unlocking.
//!
//! One task per address space (no CLONE_VM yet), so even with several CPUs a fault never
//! races with munmap of the same address space; other address spaces are only touched
//! by truncate (`unmap_mapping_range`), writeback (`harvest_dirty`) and /proc readers,
//! possibly while their owner runs on another CPU: those change PTEs atomically and
//! shoot the old translations down (`tlb`) before freeing anything. Threads (CLONE_VM)
//! will need a per-`Mm` CPU mask instead of the loaded-CR3 check and faults that
//! tolerate a racing fault on the same page.
pub mod exec;
pub mod fault;
pub mod pt;
pub mod swap;
pub mod syscalls;

use crate::memory;
use crate::pat::CacheType;
use crate::process::{self, USER_END, USER_START};
use crate::sync::Mutex;
use crate::syscall::errno::*;
use crate::vfs::pagecache::{self, AddressSpace, AddressSpaceOps};
use crate::vfs::FileRef;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use x86_64::structures::paging::PhysFrame;
use x86_64::PhysAddr;

pub const PAGE: u64 = 4096;

/// Rounded up to a page; saturates (to the last page boundary) instead of overflowing,
/// so a huge user-supplied length fails the range checks instead of panicking.
pub const fn page_up(x: u64) -> u64 { x.saturating_add(PAGE - 1) & !(PAGE - 1) }
pub const fn page_down(x: u64) -> u64 { x & !(PAGE - 1) }

// VMA flags (Linux's values).
pub const VM_READ: u32 = 0x1;
pub const VM_WRITE: u32 = 0x2;
pub const VM_EXEC: u32 = 0x4;
pub const VM_SHARED: u32 = 0x8;
pub const VM_MAYREAD: u32 = 0x10;
pub const VM_MAYWRITE: u32 = 0x20;
pub const VM_MAYEXEC: u32 = 0x40;
pub const VM_MAYSHARE: u32 = 0x80;
pub const VM_GROWSDOWN: u32 = 0x100;
pub const VM_PFNMAP: u32 = 0x400;
pub const VM_LOCKED: u32 = 0x2000;
pub const VM_IO: u32 = 0x4000;
pub const VM_DONTCOPY: u32 = 0x20000;
pub const VM_DONTEXPAND: u32 = 0x40000;
// Our own: what /proc/<pid>/maps calls the area.
pub const VM_HEAP: u32 = 0x1000_0000;
pub const VM_STACK: u32 = 0x2000_0000;

pub const VM_ACCESS: u32 = VM_READ | VM_WRITE | VM_EXEC;
pub const VM_MAYALL: u32 = VM_MAYREAD | VM_MAYWRITE | VM_MAYEXEC;

/// Where mmap() looks for free space first (bottom up), and the stack.
pub const MMAP_BASE: u64 = process::MMAP_BASE;
pub const STACK_TOP: u64 = process::STACK_TOP;
/// Initial stack VMA, and how far the stack may grow (RLIMIT_STACK).
pub const STACK_INITIAL: u64 = 128 * 1024;
pub const STACK_LIMIT: u64 = 8 << 20;
/// Kept free below the stack's growth limit (mmap won't go there).
pub const STACK_GAP: u64 = STACK_LIMIT + (1 << 20);

/// A page a driver's `VmOps::fault` provides.
pub enum FaultPage {
    /// A frame with a `struct Page` (RAM): the mapping takes its own reference.
    Page(PhysAddr),
    /// A raw frame number (device memory, or RAM the driver keeps alive until the
    /// VMA's `close`): mapped SPECIAL, no reference.
    Pfn(u64),
    /// Nothing mapped now: return and let the access fault again (Linux's
    /// VM_FAULT_NOPAGE without an inserted page). For a driver that would otherwise
    /// wait on a lock its own unmapping code holds while taking `Mm::vm`.
    Retry,
}

/// Why a fault couldn't be resolved, as the signal the process gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultError {
    /// SIGSEGV with si_code SEGV_MAPERR (1: nothing there) or SEGV_ACCERR (2: not allowed).
    Segv(i32),
    /// SIGBUS with si_code BUS_ADRERR (2: past the end of the file) or BUS_OBJERR (3: I/O
    /// error, no space).
    Bus(i32),
    /// Out of memory.
    Oom,
}
pub const SEGV_MAPERR: i32 = 1;
pub const SEGV_ACCERR: i32 = 2;
pub const BUS_ADRERR: i32 = 2;
pub const BUS_OBJERR: i32 = 3;

/// A driver's hooks for its mappings (Linux's vm_operations_struct).
#[allow(unused_variables)]
pub trait VmOps: Send + Sync {
    /// Page `addr` of `vma` was touched and isn't mapped: provide it.
    fn fault(&self, vma: &Vma, addr: u64, write: bool) -> Result<FaultPage, FaultError> { Err(FaultError::Bus(BUS_ADRERR)) }
    /// A write to a page mapped read-only in a shared VMA of this driver. None: just
    /// make it writable. Some(Ok(true)): make it writable; Some(Ok(false)): the hook
    /// handled it (retry the access).
    fn page_mkwrite(&self, vma: &Vma, addr: u64) -> Option<Result<bool, FaultError>> { None }
    /// A copy of the VMA was made (fork, or a split by munmap/mprotect).
    fn open(&self, vma: &Vma) {}
    /// A VMA (or a piece of one) went away.
    fn close(&self, vma: &Vma) {}
    /// What /proc/<pid>/maps shows instead of the file name.
    fn name(&self) -> Option<String> { None }
    /// For finding a driver's own VMAs (`zap_vmas`).
    fn as_any(&self) -> Option<&dyn core::any::Any> { None }
}

/// MAP_SHARED VMAs that may dirty page-cache pages behind the page cache's back (their
/// entries' DIRTY bits): while there are none, writeback needn't look at page tables.
static SHARED_WRITABLE: AtomicUsize = AtomicUsize::new(0);

pub fn shared_writable_vmas() -> usize { SHARED_WRITABLE.load(Ordering::Relaxed) }

/// One virtual memory area: `[start, end)`, page aligned, with one kind of contents.
pub struct Vma {
    pub start: u64,
    pub end: u64,
    pub flags: u32,
    /// Page offset in `mapping` of `start`.
    pub pgoff: u64,
    /// The file, for file mappings (also /proc/<pid>/maps and msync's fsync).
    pub file: Option<FileRef>,
    /// The page-cache object pages come from: the file's, or an anonymous shared one.
    pub mapping: Option<Arc<AddressSpace>>,
    /// Driver hooks.
    pub ops: Option<Arc<dyn VmOps>>,
    /// remap_pfn_range: the frame number mapped at `start` (linear after that).
    pub pfn: Option<u64>,
    /// Cache type of PFN mappings.
    pub cache: CacheType,
    /// The C view of this VMA (Linux's vm_area_struct, `kc::mm::CVma`): made by a C
    /// driver's mmap, or on demand when C code looks the VMA up. One object per VMA for
    /// its lifetime (it is boxed: the address stays put); `sync_cview` keeps its bounds
    /// and flags current.
    pub cview: Option<Box<crate::kc::mm::CVma>>,
    counted: bool,
}

impl Vma {
    pub fn new(start: u64, end: u64, flags: u32) -> Vma {
        Vma { start, end, flags, pgoff: 0, file: None, mapping: None, ops: None, pfn: None, cache: CacheType::WriteBack, cview: None, counted: false }
    }

    pub fn len(&self) -> u64 { self.end - self.start }
    pub fn contains(&self, addr: u64) -> bool { self.start <= addr && addr < self.end }
    pub fn is_shared(&self) -> bool { self.flags & VM_SHARED != 0 }
    pub fn is_anon(&self) -> bool { self.mapping.is_none() && self.pfn.is_none() && self.ops.is_none() }
    /// Page index in `mapping` of address `addr`.
    pub fn index_of(&self, addr: u64) -> u64 { self.pgoff + (addr - self.start) / PAGE }

    fn should_count(&self) -> bool {
        self.flags & (VM_SHARED | VM_WRITE) == VM_SHARED | VM_WRITE && self.pfn.is_none()
            && self.mapping.as_ref().is_some_and(|m| m.ops.backed())
    }

    /// Re-evaluate the SHARED_WRITABLE count after flags or the mapping changed.
    pub fn recount(&mut self) {
        let c = self.should_count();
        if c && !self.counted { SHARED_WRITABLE.fetch_add(1, Ordering::Relaxed); }
        if !c && self.counted { SHARED_WRITABLE.fetch_sub(1, Ordering::Relaxed); }
        self.counted = c;
    }

    /// Bits of the page-table entry for this VMA's pages, minus WRITABLE (decided per
    /// page) and the frame.
    pub fn pte_flags(&self) -> u64 {
        let mut f = pt::USER;
        f |= if self.flags & VM_ACCESS == 0 { pt::PROTNONE } else { pt::PRESENT };
        if self.flags & VM_EXEC == 0 { f |= pt::NX; }
        if self.is_shared() { f |= pt::SHARED; }
        if self.pfn.is_some() { f |= pt::SPECIAL; }
        // PFN mappings, and driver (`ops`) mappings of device or uncached memory.
        f |= cache_bits(self.cache);
        f
    }

    /// Can `self` (below) and `next` (right above it) become one VMA?
    fn mergeable(&self, next: &Vma) -> bool {
        self.end == next.start && self.flags == next.flags && self.ops.is_none() && next.ops.is_none()
            && self.pfn.is_none() && next.pfn.is_none()
            && match (&self.mapping, &next.mapping) {
                (None, None) => self.file.is_none() && next.file.is_none(),
                (Some(a), Some(b)) => Arc::ptr_eq(a, b) && self.index_of(self.end) == next.pgoff
                    && self.file.as_ref().map(Arc::as_ptr) == next.file.as_ref().map(Arc::as_ptr),
                _ => false,
            }
    }

    /// The piece `[at, end)` (this becomes `[start, at)`). As Linux's __split_vma, the
    /// new piece's `open` hook runs while this one still has its old bounds.
    fn split_off(&mut self, at: u64) -> Vma {
        debug_assert!(self.start < at && at < self.end);
        let mut hi = self.clone_raw();
        hi.start = at;
        hi.pgoff = self.index_of(at);
        hi.pfn = self.pfn.map(|p| p + (at - self.start) / PAGE);
        hi.sync_cview();
        hi.list_cview();
        if let Some(o) = &hi.ops { o.open(&hi); }
        self.end = at;
        self.sync_cview();
        hi
    }

    /// A driver VMA's new C view goes on its file's list (unmap_mapping_range).
    fn list_cview(&mut self) {
        if let Some(c) = &mut self.cview { crate::kc::mm::i_mmap_add(c); }
    }

    /// A copy without running the driver's `open` hook (the caller runs it once the
    /// copy is where it belongs). The C view, if any, is a new object.
    fn clone_raw(&self) -> Vma {
        let v = Vma {
            start: self.start, end: self.end, flags: self.flags, pgoff: self.pgoff, file: self.file.clone(),
            mapping: self.mapping.clone(), ops: self.ops.clone(), pfn: self.pfn, cache: self.cache,
            cview: self.cview.clone(), counted: self.counted,
        };
        if v.counted { SHARED_WRITABLE.fetch_add(1, Ordering::Relaxed); }
        v
    }

    /// The copy of this VMA in another address space (fork).
    pub fn clone_into(&self, mm: &Mm) -> Vma {
        let mut v = self.clone_raw();
        if let Some(c) = &mut v.cview { c.vm_mm = mm.cmm(); }
        v.list_cview();
        if let Some(o) = &v.ops { o.open(&v); }
        v
    }

    /// Bring the C view up to date with the VMA (after a split or an mprotect).
    pub fn sync_cview(&mut self) {
        let (s, e, p, f) = (self.start, self.end, self.pgoff, self.flags);
        if let Some(c) = &mut self.cview { crate::kc::mm::cview_update(c, s, e, p, f); }
    }
}

/// PWT/PCD bits of a cache type (PAT index 0..3; see pat.rs for the table).
pub fn cache_bits(c: CacheType) -> u64 {
    match c {
        CacheType::WriteBack => 0,
        CacheType::WriteCombining => pt::PWT,
        CacheType::UncachedMinus => pt::PCD,
        _ => pt::PCD | pt::PWT,
    }
}

impl Clone for Vma {
    fn clone(&self) -> Vma {
        let mut v = self.clone_raw();
        v.list_cview();
        if let Some(o) = &v.ops { o.open(&v); }
        v
    }
}

impl Drop for Vma {
    fn drop(&mut self) {
        if self.counted { SHARED_WRITABLE.fetch_sub(1, Ordering::Relaxed); }
        if let Some(c) = &mut self.cview { crate::kc::mm::i_mmap_remove(c); }
        if let Some(o) = self.ops.take() { o.close(self); }
    }
}

/// The VMA list and heap bounds, under `Mm::vm`.
pub struct VmState {
    /// By start address; never overlapping.
    pub vmas: BTreeMap<u64, Vma>,
    pub brk_start: u64,
    pub brk: u64,
}

impl VmState {
    pub fn new() -> VmState { VmState { vmas: BTreeMap::new(), brk_start: 0, brk: 0 } }

    /// The VMA containing `addr`.
    pub fn find(&self, addr: u64) -> Option<&Vma> {
        self.vmas.range(..=addr).next_back().map(|(_, v)| v).filter(|v| v.contains(addr))
    }
    pub fn find_mut(&mut self, addr: u64) -> Option<&mut Vma> {
        self.vmas.range_mut(..=addr).next_back().map(|(_, v)| v).filter(|v| v.contains(addr))
    }

    /// VMAs intersecting `[start, end)`, in order.
    pub fn overlapping(&self, start: u64, end: u64) -> impl Iterator<Item = &Vma> {
        let first = self.vmas.range(..=start).next_back().filter(|(_, v)| v.end > start).map(|(&k, _)| k).unwrap_or(start);
        self.vmas.range(first..end).map(|(_, v)| v).filter(move |v| v.end > start)
    }

    pub fn is_free(&self, start: u64, end: u64) -> bool { self.overlapping(start, end).next().is_none() }

    /// Is `[start, end)` covered by VMAs with no holes?
    pub fn covered(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        for v in self.overlapping(start, end) {
            if v.start > at { return false; }
            at = v.end;
        }
        at >= end
    }

    /// Make `addr` a VMA boundary (split the VMA containing it).
    pub fn split(&mut self, addr: u64) {
        let Some(&k) = self.vmas.range(..addr).next_back().map(|(k, _)| k) else { return };
        let v = self.vmas.get_mut(&k).unwrap();
        if v.end <= addr { return; }
        let hi = v.split_off(addr);
        self.vmas.insert(addr, hi);
    }

    /// Take the VMAs in `[start, end)` out (splitting at the edges). The caller zaps their
    /// pages and drops them once `vm` is unlocked.
    pub fn remove_range(&mut self, start: u64, end: u64) -> Vec<Vma> {
        self.split(start);
        self.split(end);
        let keys: Vec<u64> = self.vmas.range(start..end).map(|(&k, _)| k).collect();
        keys.into_iter().map(|k| self.vmas.remove(&k).unwrap()).collect()
    }

    pub fn insert(&mut self, mut v: Vma) {
        if !self.is_free(v.start, v.end) {
            for o in self.vmas.values() { crate::serial_println!("[mm]   vma {:#x}..{:#x} flags {:#x}", o.start, o.end, o.flags); }
            panic!("overlapping VMA {:#x}..{:#x} flags {:#x}", v.start, v.end, v.flags);
        }
        v.recount();
        self.vmas.insert(v.start, v);
    }

    /// Merge the VMAs around `addr` with their neighbours where possible. Returns the
    /// merged-away VMAs (to drop after unlocking).
    pub fn merge_around(&mut self, addr: u64, dead: &mut Vec<Vma>) {
        for probe in [addr, addr.saturating_sub(1)] {
            let Some(&k) = self.vmas.range(..=probe).next_back().map(|(k, _)| k) else { continue };
            loop {
                let Some((&nk, next)) = self.vmas.range(k + 1..).next() else { break };
                if !self.vmas[&k].mergeable(next) { break; }
                let end = next.end;
                dead.push(self.vmas.remove(&nk).unwrap());
                self.vmas.get_mut(&k).unwrap().end = end;
            }
        }
    }

    /// Highest free range of `len` bytes in `[lo, hi)`.
    pub fn find_free_top(&self, len: u64, lo: u64, hi: u64) -> Option<u64> {
        let mut top = hi;
        for v in self.vmas.range(..hi).rev().map(|(_, v)| v) {
            if v.end <= lo { break; }
            if top >= v.end && top - v.end >= len { break; }
            top = top.min(if v.flags & VM_GROWSDOWN != 0 { v.end.saturating_sub(STACK_GAP) } else { v.start });
        }
        (top >= lo && top - lo >= len).then(|| page_down(top - len))
    }

    /// Lowest free range of `len` bytes in `[lo, hi)`.
    pub fn find_free(&self, len: u64, lo: u64, hi: u64) -> Option<u64> {
        let mut at = lo;
        for v in self.overlapping(lo, hi) {
            // Leave room for a stack below its VMA to grow.
            let limit = if v.flags & VM_GROWSDOWN != 0 { v.end.saturating_sub(STACK_GAP).max(lo) } else { v.start };
            if limit >= at && limit - at >= len { return Some(at); }
            at = at.max(v.end);
        }
        (hi >= at && hi - at >= len).then_some(at)
    }

    /// Pages in all VMAs.
    pub fn total_pages(&self) -> u64 { self.vmas.values().map(|v| v.len() / PAGE).sum() }
}

/// What a program may use of its address space: depends on whether it is a 32-bit one.
#[derive(Debug, PartialEq, Eq)]
pub struct Layout {
    /// A 32-bit program's.
    pub compat: bool,
    /// Where its mappings end (a 32-bit program also has some of the kernel's making
    /// above, `compat`).
    pub end: u64,
    pub stack_top: u64,
    /// Where position-independent programs go.
    pub dyn_base: u64,
    /// mmap picks addresses from here up; for 32-bit programs from the top down, so that
    /// the heap, low in their small space, can grow.
    pub mmap_base: u64,
    /// Highest address mmap hands out (room is left for the stack to grow).
    pub mmap_top: u64,
}

pub static LAYOUT_64: Layout = Layout {
    compat: false, end: USER_END, stack_top: STACK_TOP, dyn_base: exec::ET_DYN_BASE, mmap_base: MMAP_BASE, mmap_top: STACK_TOP - STACK_GAP,
};
pub static LAYOUT_32: Layout = Layout {
    compat: true, end: crate::compat::TASK_SIZE, stack_top: crate::compat::STACK_TOP, dyn_base: crate::compat::ET_DYN_BASE,
    mmap_base: USER_START, mmap_top: crate::compat::STACK_TOP - STACK_GAP,
};

impl Layout {
    /// A free place for a new mapping.
    pub fn find(&self, vm: &VmState, len: u64) -> Option<u64> {
        if self.compat { return vm.find_free_top(len, self.mmap_base, self.mmap_top); }
        vm.find_free(len, self.mmap_base, self.mmap_top).or_else(|| vm.find_free(len, USER_START, self.mmap_top))
    }
}

/// A user address space.
pub struct Mm {
    pub layout: &'static Layout,
    /// The C view (Linux's mm_struct, `kc::mm::CMm`).
    pub c: crate::kc::mm::CMm,
    pub l4: PhysFrame,
    pub vm: Mutex<VmState>,
    /// Pages mapped (resident).
    pub rss: AtomicU64,
    /// Pages in VMAs (updated by every VMA change).
    pub total_vm: AtomicU64,
}

pub type MmRef = Arc<Mm>;

static MMS: AtomicUsize = AtomicUsize::new(0);

/// Address spaces alive (leak checks).
pub fn mm_count() -> usize { MMS.load(Ordering::Relaxed) }

impl Mm {
    /// An empty address space.
    pub fn new(layout: &'static Layout) -> Result<MmRef, i64> {
        let l4 = memory::with(|m| pt::new_l4(m)).ok_or(ENOMEM)?;
        MMS.fetch_add(1, Ordering::Relaxed);
        Ok(Arc::new(Mm { layout, c: crate::kc::mm::CMm::new(), l4, vm: Mutex::new(VmState::new()), rss: AtomicU64::new(0), total_vm: AtomicU64::new(0) }))
    }

    /// The C `struct mm_struct *` of this address space.
    pub fn cmm(&self) -> *mut crate::kc::mm::CMm { &self.c as *const _ as *mut _ }

    pub fn update_total(&self, vm: &VmState) { self.total_vm.store(vm.total_pages(), Ordering::Relaxed); }

    /// Unmap `[start, end)` from the page tables (the VMAs are the caller's business).
    /// Dirty shared pages are passed to the page cache.
    pub fn zap(&self, start: u64, end: u64) {
        let mut dirty = Vec::new();
        let n = memory::with(|m| pt::zap(m, self.l4, start, end, &mut dirty));
        self.rss.fetch_sub(n, Ordering::Relaxed);
        mark_dirty_pages(dirty);
    }
}

impl Drop for Mm {
    fn drop(&mut self) {
        // Off unmap_mapping_range's lists before the page tables go.
        for v in self.vm.get_mut().vmas.values_mut() {
            if let Some(c) = &mut v.cview { crate::kc::mm::i_mmap_remove(c); }
        }
        let mut dirty = Vec::new();
        memory::with(|m| {
            if pt::is_active(self.l4) { crate::tlb::load_cr3(m.kernel_l4); }
            pt::zap(m, self.l4, USER_START, USER_END, &mut dirty);
            pt::free_l4(m, self.l4);
        });
        mark_dirty_pages(dirty);
        MMS.fetch_sub(1, Ordering::Relaxed);
        // The VMAs (files, driver objects) go with the fields.
    }
}

/// Tell the page cache about pages the CPU dirtied through shared mappings. Each comes
/// with a reference (dropped here). Pages no longer in the cache (truncated) are
/// skipped.
pub fn mark_dirty_pages(pages: Vec<u64>) {
    for pa in pages {
        let p = crate::page::page(PhysAddr::new(pa));
        let r = unsafe { pagecache::PageRef::from_raw(PhysAddr::new(pa)) };
        let mp = p.mapping.load(Ordering::Acquire);
        if mp == 0 { continue; }
        // The mapping is alive: the page is in it, and leaving it needs the page lock.
        let sleep_ok = crate::process::can_sleep();
        if sleep_ok { p.lock(); } else if !p.trylock() { continue; }
        if p.mapping.load(Ordering::Acquire) == mp {
            let m = unsafe { &*(mp as *const AddressSpace) };
            m.set_dirty(&r, 0xFF);
        }
        p.unlock();
        drop(r);
    }
}

// ---------------- anonymous shared memory ----------------

/// Pages of MAP_SHARED|MAP_ANONYMOUS memory: an unnamed page-cache object that reads as
/// zeros and is never written back (Linux's shmem).
struct ZeroAops;

impl AddressSpaceOps for ZeroAops {
    fn readpages(&self, _start: u64, bufs: &mut [&mut [u8]]) -> crate::vfs::Result<()> {
        for b in bufs.iter_mut() { b.fill(0); }
        Ok(())
    }
    fn backed(&self) -> bool { false }
}

pub fn shmem_object() -> Arc<AddressSpace> { AddressSpace::new_raw(0, Box::new(ZeroAops)) }

/// Make `vma` anonymous shared memory (MAP_SHARED of /dev/zero or MAP_ANONYMOUS).
pub fn make_shmem(vma: &mut Vma) {
    vma.file = None;
    vma.mapping = Some(shmem_object());
    vma.pgoff = 0;
}

// ---------------- device mappings ----------------

/// Map the physical range at `phys` linearly into the whole of `vma` (Linux's
/// remap_pfn_range for a driver's mmap hook). The entries are SPECIAL: no frame
/// references, nothing is copied on write; fork shares them. `size` must cover the VMA.
pub fn remap_pfn_range(vma: &mut Vma, phys: u64, size: u64, cache: CacheType) -> Result<(), i64> {
    if phys % PAGE != 0 { return Err(EINVAL); }
    if size < vma.len() { return Err(EINVAL); }
    vma.pfn = Some(phys / PAGE);
    vma.cache = cache;
    vma.mapping = None;
    vma.flags |= VM_PFNMAP | VM_IO | VM_DONTEXPAND;
    Ok(())
}

/// Fill in every page of a PFN-mapped VMA now (mmap does this right after the driver's
/// hook, like Linux: device mappings never fault).
pub fn populate_pfn(mm: &Mm, vma: &Vma) -> Result<(), i64> {
    let Some(pfn) = vma.pfn else { return Ok(()) };
    let flags = vma.pte_flags() | if vma.flags & VM_WRITE != 0 { pt::WRITABLE } else { 0 };
    memory::with(|m| {
        let mut va = vma.start;
        while va < vma.end {
            let e = pt::entry(m, mm.l4, va, true).ok_or(ENOMEM)?;
            if !pt::is_mapped(*e) { mm.rss.fetch_add(1, Ordering::Relaxed); }
            *e = ((pfn + (va - vma.start) / PAGE) * PAGE) | flags;
            pt::flush_page(mm.l4, va);
            va += PAGE;
        }
        Ok(())
    })
}

// ---------------- other address spaces ----------------

/// Unmap every page of every VMA `pred` picks, in every address space (Linux's
/// unmap_mapping_range on a driver's file: the VMAs stay, later accesses fault and the
/// driver's `fault` decides). Takes each `Mm::vm`, so don't hold one.
pub fn zap_vmas(pred: impl Fn(&Vma) -> bool) {
    if !process::sched_running() { return; }
    for mm in all_mms() {
        let vm = mm.vm.lock();
        let ranges: Vec<(u64, u64)> = vm.vmas.values().filter(|v| pred(v)).map(|v| (v.start, v.end)).collect();
        for (s, e) in ranges { mm.zap(s, e); }
        drop(vm);
    }
}

/// Every user address space (with an extra reference each: drop them outside locks).
pub(crate) fn all_mms() -> Vec<MmRef> {
    process::with_sched(|s| s.procs.values().filter_map(|p| p.space.clone()).collect())
}

/// The address space of process `pid`.
pub fn mm_of(pid: process::Pid) -> Option<MmRef> {
    process::with_sched(|s| s.procs.get(&pid).and_then(|p| p.space.clone()))
}

/// The current process's address space.
pub fn current_mm() -> Option<MmRef> { process::with_current(|p| p.space.clone()) }

/// Unmap pages from index `from` on of `mapping` in every address space (truncate).
/// Private copies made from those pages go too: past the end of a file, every
/// mapping of it is SIGBUS.
pub fn unmap_mapping_range(mapping: &AddressSpace, from: u64) {
    let mms = if process::sched_running() { all_mms() } else { Vec::new() };
    for mm in mms {
        let vm = mm.vm.lock();
        let ranges: Vec<(u64, u64)> = vm.vmas.values()
            .filter(|v| v.mapping.as_ref().is_some_and(|m| core::ptr::eq(Arc::as_ptr(m), mapping)))
            .filter(|v| v.index_of(v.end) > from)
            .map(|v| (v.start + from.saturating_sub(v.pgoff) * PAGE, v.end))
            .collect();
        for (s, e) in ranges { mm.zap(s, e); }
        drop(vm);
    }
}

/// Move the CPU's DIRTY bits of shared mappings (of `only`, or of every mapping) to the
/// page cache, so writeback sees those pages. Address spaces whose VMA lock is busy
/// are skipped (their pages are caught next time, or when they're unmapped).
pub fn harvest_dirty(only: Option<&AddressSpace>) {
    if shared_writable_vmas() == 0 || !process::can_sleep() { return; }
    let mut dirty = Vec::new();
    for mm in all_mms() {
        let Some(vm) = mm.vm.try_lock() else { continue };
        for v in vm.vmas.values() {
            let Some(m) = &v.mapping else { continue };
            if !v.counted || only.is_some_and(|o| !core::ptr::eq(Arc::as_ptr(m), o)) { continue; }
            memory::with(|mem| pt::for_each_mapped(mem, mm.l4, v.start, v.end, |va, e| {
                if *e & pt::DIRTY != 0 && *e & pt::SPECIAL == 0 {
                    // Atomically: the address space may be running on another CPU, whose
                    // MMU sets accessed/dirty bits with locked writes. Writes through its
                    // stale TLB entry land before the (synchronous) flush returns, so
                    // the page is dirty in the page cache before writeback can look.
                    pt::clear_bits(e, pt::DIRTY);
                    pt::flush_page(mm.l4, va);
                    crate::page::get_page(PhysAddr::new(pt::frame_of(*e)));
                    dirty.push(pt::frame_of(*e));
                }
            }));
        }
        drop(vm);
    }
    mark_dirty_pages(dirty);
}

/// Page-cache pages mapped into some address space (/proc/meminfo "Mapped").
pub fn mapped_file_pages() -> u64 {
    use crate::page::*;
    (1..=max_pfn()).filter_map(pfn_to_page)
        .filter(|p| p.count() != 0 && p.test(PG_PAGECACHE) && p.mapcount.load(Ordering::Relaxed) != 0).count() as u64
}

// ---------------- /proc/<pid>/maps ----------------

fn vma_name(v: &Vma, root: &crate::vfs::Path) -> String {
    if let Some(n) = v.ops.as_ref().and_then(|o| o.name()) { return n; }
    if let Some(f) = &v.file { return crate::vfs::mount::d_path(&f.path, root); }
    if v.flags & VM_HEAP != 0 { return String::from("[heap]"); }
    if v.flags & VM_STACK != 0 { return String::from("[stack]"); }
    if v.mapping.is_some() { return String::from("/dev/zero (deleted)"); }
    String::new()
}

/// Where `addr` is in `pid`'s address space, for crash reports: "file+0xoffset" (the
/// offset in the file, as addr2line wants it) or the area's name.
pub fn describe_addr(pid: process::Pid, addr: u64) -> Option<String> {
    let mm = mm_of(pid)?;
    let root = crate::vfs::current_root();
    let vm = mm.vm.lock();
    let v = vm.vmas.values().find(|v| v.start <= addr && addr < v.end)?;
    let name = vma_name(v, &root);
    let off = addr - v.start + if v.file.is_some() { v.pgoff * PAGE } else { 0 };
    Some(alloc::format!("{}+{:#x}", if name.is_empty() { "anon" } else { &name }, off))
}

/// /proc/<pid>/maps (and smaps with `detail`).
pub fn proc_maps(pid: process::Pid, detail: bool) -> Option<Vec<u8>> {
    use core::fmt::Write;
    let mm = mm_of(pid)?;
    let root = crate::vfs::current_root();
    let mut out = String::new();
    let vm = mm.vm.lock();
    // (Not a 32-bit program's scratch areas: it can't reach them, or parse such addresses.)
    let reach = if mm.layout.compat { 1 << 32 } else { u64::MAX };
    for v in vm.vmas.values().filter(|v| v.start < reach) {
        let (dev, ino) = v.file.as_ref().map(|f| (f.inode.sb.dev, f.inode.ino)).unwrap_or((0, 0));
        let perms = [
            if v.flags & VM_READ != 0 { 'r' } else { '-' },
            if v.flags & VM_WRITE != 0 { 'w' } else { '-' },
            if v.flags & VM_EXEC != 0 { 'x' } else { '-' },
            if v.is_shared() { 's' } else { 'p' },
        ];
        let line = alloc::format!("{:08x}-{:08x} {}{}{}{} {:08x} {:02x}:{:02x} {}",
            v.start, v.end, perms[0], perms[1], perms[2], perms[3],
            if v.file.is_some() || v.pfn.is_some() { v.pgoff * PAGE } else { 0 },
            crate::vfs::major(dev), crate::vfs::minor(dev), ino);
        let name = vma_name(v, &root);
        if name.is_empty() { let _ = writeln!(out, "{}", line); } else { let _ = writeln!(out, "{:<72} {}", line, name); }
        if detail {
            let (mut rss, mut shared, mut dirty, mut anon, mut swapped) = (0u64, 0u64, 0u64, 0u64, 0u64);
            memory::with(|m| pt::for_each_entry(m, mm.l4, v.start, v.end, |_, e| {
                if pt::is_swap(*e) { swapped += 1; return; }
                if !pt::is_mapped(*e) { return; }
                rss += 1;
                if *e & pt::DIRTY != 0 { dirty += 1; }
                if *e & pt::SPECIAL == 0 {
                    let p = crate::page::page(PhysAddr::new(pt::frame_of(*e)));
                    if p.mapcount.load(Ordering::Relaxed) > 1 { shared += 1; }
                    if p.test(crate::page::PG_ANON) { anon += 1; }
                }
            }));
            let _ = write!(out, "Size:           {:>8} kB\nKernelPageSize:        4 kB\nMMUPageSize:           4 kB\nRss:            {:>8} kB\nPss:            {:>8} kB\nShared_Clean:          0 kB\nShared_Dirty:          0 kB\nPrivate_Clean:         0 kB\nPrivate_Dirty:         0 kB\nReferenced:     {:>8} kB\nAnonymous:      {:>8} kB\nSwap:           {:>8} kB\nShared:         {:>8} kB\nDirty:          {:>8} kB\nLocked:                0 kB\nVmFlags: {}\n",
                v.len() / 1024, rss * 4, rss * 4, rss * 4, anon * 4, swapped * 4, shared * 4, dirty * 4, vm_flags_str(v.flags));
        }
    }
    drop(vm);
    Some(out.into_bytes())
}

fn vm_flags_str(f: u32) -> String {
    let mut s = String::new();
    for (bit, name) in [(VM_READ, "rd"), (VM_WRITE, "wr"), (VM_EXEC, "ex"), (VM_SHARED, "sh"), (VM_MAYREAD, "mr"),
                        (VM_MAYWRITE, "mw"), (VM_MAYEXEC, "me"), (VM_MAYSHARE, "ms"), (VM_GROWSDOWN, "gd"),
                        (VM_PFNMAP, "pf"), (VM_LOCKED, "lo"), (VM_IO, "io"), (VM_DONTCOPY, "dc"), (VM_DONTEXPAND, "de")] {
        if f & bit != 0 { s += name; s.push(' '); }
    }
    s
}

// ---------------- fork ----------------

/// fork(): copy an address space. Private pages are shared copy-on-write (writable
/// entries become read-only + COW on both sides); MAP_SHARED and PFN mappings are
/// shared as they are; VM_DONTCOPY areas (MADV_DONTFORK) are left out.
pub fn fork_mm(parent: &Mm) -> Result<MmRef, i64> {
    let child = Mm::new(parent.layout)?;
    pagecache::ensure_free(parent.rss.load(Ordering::Relaxed) / 256 + 16);
    let vm = parent.vm.lock();
    let mut cvm = child.vm.lock();
    cvm.brk_start = vm.brk_start;
    cvm.brk = vm.brk;
    let ok = memory::with(|m| {
        let mut copies: Vec<(u64, u64)> = Vec::new();
        for v in vm.vmas.values() {
            if v.flags & VM_DONTCOPY != 0 { continue; }
            copies.clear();
            pt::for_each_entry(m, parent.l4, v.start, v.end, |va, e| {
                if pt::is_swap(*e) {
                    // The child gets the swap entry too: one more count on the slot.
                    swap::dup(*e);
                    copies.push((va, *e));
                    return;
                }
                if *e & (pt::SHARED | pt::SPECIAL) == 0 && *e & pt::WRITABLE != 0 {
                    *e = (*e & !pt::WRITABLE) | pt::COW;
                }
                copies.push((va, *e));
            });
            for (i, &(va, e)) in copies.iter().enumerate() {
                let Some(ce) = pt::entry(m, child.l4, va, true) else {
                    // The swap counts taken for entries not copied go back (the child's
                    // own are freed when it is dropped).
                    for &(_, e) in &copies[i..] { if pt::is_swap(e) { swap::free(e); } }
                    return false;
                };
                *ce = e;
                if pt::is_swap(e) { continue; }
                if e & pt::SPECIAL == 0 { m.share_frame(PhysFrame::containing_address(PhysAddr::new(pt::frame_of(e)))); }
                child.rss.fetch_add(1, Ordering::Relaxed);
            }
        }
        // The parent's entries lost WRITABLE.
        crate::tlb::flush_user_all(parent.l4);
        true
    });
    if ok {
        for v in vm.vmas.values().filter(|v| v.flags & VM_DONTCOPY == 0) {
            let mut c = v.clone_into(&child);
            c.flags &= !VM_LOCKED; // memory locks are not inherited
            c.sync_cview();
            cvm.vmas.insert(v.start, c);
        }
        child.update_total(&cvm);
    }
    drop(cvm);
    drop(vm);
    if ok { Ok(child) } else { Err(ENOMEM) }
}

/// Make `addr` of `mm` an anonymous private mapping of `len` bytes (kernel users and
/// tests). Replaces whatever was there.
pub fn map_anon(mm: &Mm, addr: u64, len: u64, flags: u32) -> Result<(), i64> {
    let (start, end) = (page_down(addr), page_up(addr + len));
    if start < USER_START || end > USER_END { return Err(EINVAL); }
    let mut vm = mm.vm.lock();
    let dead = vm.remove_range(start, end);
    mm.zap(start, end);
    vm.insert(Vma::new(start, end, flags | VM_MAYALL));
    mm.update_total(&vm);
    drop(vm);
    drop(dead);
    Ok(())
}
