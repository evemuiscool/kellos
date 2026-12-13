//! User page tables, as raw entries.
//!
//! Every function takes `&mut Memory` as proof that `memory::MEMORY` is held: user page
//! tables (the lower half of an address space's PML4, slots 0..256, and everything
//! below it) belong to that lock. A user PML3 is allocated when the first page in its
//! 512 GiB slot is mapped and freed when the slot is empty again. The tables of an address space that is not active may be changed freely (no
//! CPU caches them: user pages are never global and every CR3 switch flushes them);
//! for the active one we invalidate what we change.
//!
//! ## Leaf entries
//!
//! Hardware bits: PRESENT, WRITABLE, USER, PWT/PCD (cache type, see pat.rs: WB = none,
//! WC = PWT, UC- = PCD, UC = PCD|PWT), ACCESSED, DIRTY, NX. Software bits:
//!
//! | bit | name      | meaning                                                          |
//! |-----|-----------|------------------------------------------------------------------|
//! | 9   | `COW`     | private page that is writable in principle but shared (fork,     |
//! |     |           | page cache): the first write copies it                           |
//! | 10  | `SPECIAL` | a raw frame (`remap_pfn_range`): no `struct Page` reference      |
//! | 11  | `SHARED`  | a page of a MAP_SHARED mapping: fork keeps it as it is, and its  |
//! |     |           | DIRTY bit is reported to the page cache                          |
//! | 58  | `PROTNONE`| a page of a PROT_NONE range: PRESENT is clear (any access        |
//! |     |           | faults), the frame and its reference stay                        |
//!
//! A *mapped* entry is one with PRESENT or PROTNONE: it holds one reference to its frame
//! (unless SPECIAL) and counts in the frame's `mapcount`.
//!
//! ## Swap entries
//!
//! A private anonymous page that was swapped out (swap.rs) leaves a *swap entry*: not
//! mapped (PRESENT and PROTNONE clear), bit 62 (`SWAPENT`) set, the swap area in bits
//! 1..4 and the slot in bits 12..52. It holds one count on its slot (`swap::dup`/`free`)
//! and no frame. Only `fault.rs` turns it back into a page; `zap` frees the slot, fork
//! copies it (one more count) and mremap moves it.
use crate::memory::{self, Memory};
use crate::page;
use alloc::vec::Vec;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::PhysFrame;
use x86_64::PhysAddr;

pub const PRESENT: u64 = 1 << 0;
pub const WRITABLE: u64 = 1 << 1;
pub const USER: u64 = 1 << 2;
pub const PWT: u64 = 1 << 3;
pub const PCD: u64 = 1 << 4;
pub const ACCESSED: u64 = 1 << 5;
pub const DIRTY: u64 = 1 << 6;
pub const COW: u64 = 1 << 9;
pub const SPECIAL: u64 = 1 << 10;
pub const SHARED: u64 = 1 << 11;
pub const PROTNONE: u64 = 1 << 58;
/// A swap entry (only in entries that are not mapped).
pub const SWAPENT: u64 = 1 << 62;
const SWP_TYPE_SHIFT: u32 = 1;
const SWP_TYPE_MASK: u64 = 0x7;
const SWP_OFF_MASK: u64 = (1 << 40) - 1;
pub const NX: u64 = 1 << 63;
pub const ADDR: u64 = memory::pte::ADDR;

const TABLE_FLAGS: u64 = PRESENT | WRITABLE | USER;

/// Present or PROT_NONE: holds a frame.
#[inline]
pub fn is_mapped(e: u64) -> bool { e & (PRESENT | PROTNONE) != 0 }

#[inline]
pub fn frame_of(e: u64) -> u64 { e & ADDR }

/// A swapped-out page (see "Swap entries").
#[inline]
pub fn is_swap(e: u64) -> bool { e & (PRESENT | PROTNONE) == 0 && e & SWAPENT != 0 }

/// The swap entry for slot `off` of swap area `ty`.
#[inline]
pub fn swp_entry(ty: usize, off: u64) -> u64 {
    debug_assert!((ty as u64) <= SWP_TYPE_MASK && off <= SWP_OFF_MASK);
    SWAPENT | (ty as u64) << SWP_TYPE_SHIFT | off << 12
}

/// (area, slot) of a swap entry.
#[inline]
pub fn swp_decode(e: u64) -> (usize, u64) { (((e >> SWP_TYPE_SHIFT) & SWP_TYPE_MASK) as usize, (e >> 12) & SWP_OFF_MASK) }

fn table(pa: u64) -> &'static mut [u64; 512] { unsafe { &mut *((memory::phys_offset() + pa) as *mut [u64; 512]) } }

/// PML4 slots user space may use: the lower half (Linux's 47-bit, 128 TiB layout).
pub const USER_SLOTS: usize = 256;

fn l4_table(l4: PhysFrame) -> &'static mut [u64; 512] { table(l4.start_address().as_u64()) }

/// The present PML3 of the slot holding `va`, if any.
fn l3_at(l4: PhysFrame, va: u64) -> Option<u64> {
    let i4 = ((va >> 39) & 511) as usize;
    debug_assert!(i4 < USER_SLOTS, "user page-table walk at {:#x}", va);
    let e = l4_table(l4)[i4];
    (e & PRESENT != 0).then_some(e & ADDR)
}

/// The next 512 GiB slot boundary after `va`.
#[inline]
fn next_slot(va: u64) -> u64 { ((va >> 39) + 1) << 39 }

pub fn is_active(l4: PhysFrame) -> bool { Cr3::read().0 == l4 }

/// Clear `bits` in a PTE atomically (the MMU of another CPU may be updating it).
#[inline]
pub fn clear_bits(e: &mut u64, bits: u64) {
    unsafe { (*(e as *mut u64 as *const core::sync::atomic::AtomicU64)).fetch_and(!bits, core::sync::atomic::Ordering::AcqRel) };
}

#[inline]
pub fn flush_page(l4: PhysFrame, va: u64) {
    // Here and on any other CPU that has this address space loaded (tlb.rs).
    crate::tlb::flush_user(l4, va, 1);
}

/// A fresh address space: a PML4 copying the kernel's higher half, with an empty lower
/// half for user space (PML3s come on demand).
pub fn new_l4(m: &mut Memory) -> Option<PhysFrame> {
    let l4 = m.alloc_zeroed_frame()?;
    let k = table(m.kernel_l4.start_address().as_u64());
    assert!(k[..USER_SLOTS].iter().all(|&e| e & PRESENT == 0), "the kernel maps something in the lower half (user space)");
    l4_table(l4)[USER_SLOTS..].copy_from_slice(&k[USER_SLOTS..]);
    Some(l4)
}

/// Free the PML4 of an address space (and any user PML3 still hooked in, which must be
/// empty). Everything in it must have been zapped first.
pub fn free_l4(_m: &mut Memory, l4: PhysFrame) {
    let t = l4_table(l4);
    for e in &mut t[..USER_SLOTS] {
        if *e & PRESENT == 0 { continue; }
        let l3 = *e & ADDR;
        debug_assert!(table(l3).iter().all(|&e| e & PRESENT == 0), "freeing an address space that still maps something");
        *e = 0;
        crate::frame::free_frame(PhysAddr::new(l3));
    }
    crate::frame::free_frame(l4.start_address());
}

/// The leaf entry for `va`, allocating page tables on the way if `alloc` (None if out
/// of memory, or if not allocating and a table is missing).
pub fn entry(_m: &mut Memory, l4: PhysFrame, va: u64, alloc: bool) -> Option<&'static mut u64> {
    debug_assert!(va < (USER_SLOTS as u64) << 39, "user page-table walk at {:#x}", va);
    let mut t = l4.start_address().as_u64();
    for level in [4u32, 3, 2] {
        let e = &mut table(t)[((va >> (12 + 9 * (level - 1))) & 511) as usize];
        if *e & PRESENT == 0 {
            if !alloc { return None; }
            let f = crate::frame::alloc_frame()?.as_u64();
            table(f).fill(0);
            *e = f | TABLE_FLAGS;
        }
        t = *e & ADDR;
    }
    Some(&mut table(t)[((va >> 12) & 511) as usize])
}

/// The leaf entry for `va` (0 if nothing there).
pub fn get(m: &mut Memory, l4: PhysFrame, va: u64) -> u64 { entry(m, l4, va, false).map(|e| *e).unwrap_or(0) }

/// Call `f(va, entry)` for every mapped entry in `[start, end)` (page aligned).
pub fn for_each_mapped(m: &mut Memory, l4: PhysFrame, start: u64, end: u64, mut f: impl FnMut(u64, &mut u64)) {
    for_each_entry(m, l4, start, end, |va, e| if is_mapped(*e) { f(va, e) });
}

/// Call `f(va, entry)` for every non-empty leaf entry in `[start, end)`: mapped ones and
/// swap entries.
pub fn for_each_entry(_m: &mut Memory, l4: PhysFrame, start: u64, end: u64, mut f: impl FnMut(u64, &mut u64)) {
    let mut va = start;
    while va < end {
        let Some(l3) = l3_at(l4, va) else { va = next_slot(va); continue };
        let l3 = table(l3);
        let e3 = l3[((va >> 30) & 511) as usize];
        if e3 & PRESENT == 0 { va = ((va >> 30) + 1) << 30; continue; }
        let next2 = ((va >> 21) + 1) << 21;
        let e2 = table(e3 & ADDR)[((va >> 21) & 511) as usize];
        if e2 & PRESENT == 0 { va = next2; continue; }
        let l1 = table(e2 & ADDR);
        let stop = end.min(next2);
        while va < stop {
            let e = &mut l1[((va >> 12) & 511) as usize];
            if *e != 0 { f(va, e); }
            va += 4096;
        }
    }
}

/// Unmap `[start, end)`: drop every mapped entry's frame reference (freeing frames
/// nobody else uses), free page tables left empty, and flush the TLB on every CPU that
/// has `l4` loaded. Frames and tables are only released after that flush, so no CPU can
/// still reach them through a stale translation.
/// Frames of SHARED entries the CPU marked dirty are pushed to `dirty` with a reference
/// held (the caller tells the page cache, then drops it). Swap entries are cleared and
/// their slots freed. Returns the pages unmapped (resident ones: swap entries don't count).
pub fn zap(m: &mut Memory, l4: PhysFrame, start: u64, end: u64, dirty: &mut Vec<u64>) -> u64 {
    // Frames and page tables are freed in batches, each after a TLB flush (nothing may
    // reuse them while a stale TLB entry can still reach them). The batches live on the
    // stack: this is how memory comes back, so it must not need any (an exiting process
    // with a few GiB mapped when memory is exhausted).
    let mut batch = ZapBatch { frames: [0; ZAP_BATCH], nf: 0, tables: [0; ZAP_BATCH], nt: 0 };
    let mut n = 0;
    let mut freed_tables = false;
    let mut va = start;
    while va < end {
        let i4 = ((va >> 39) & 511) as usize;
        let Some(l3pa) = l3_at(l4, va) else { va = next_slot(va); continue };
        let l3 = table(l3pa);
        let i3 = ((va >> 30) & 511) as usize;
        if l3[i3] & PRESENT == 0 {
            va = ((va >> 30) + 1) << 30;
            free_l3_if_empty(m, l4, i4, l3pa, va, end, &mut batch, &mut freed_tables);
            continue;
        }
        let l2pa = l3[i3] & ADDR;
        let l2 = table(l2pa);
        let i2 = ((va >> 21) & 511) as usize;
        let next2 = ((va >> 21) + 1) << 21;
        if l2[i2] & PRESENT != 0 {
            let l1pa = l2[i2] & ADDR;
            let l1 = table(l1pa);
            let stop = end.min(next2);
            while va < stop {
                let e = &mut l1[((va >> 12) & 511) as usize];
                if is_mapped(*e) {
                    // Atomic: another CPU running this address space may be setting the
                    // dirty bit right now.
                    let old = unsafe { (*(e as *mut u64 as *const core::sync::atomic::AtomicU64)).swap(0, core::sync::atomic::Ordering::AcqRel) };
                    n += 1;
                    if old & SPECIAL == 0 {
                        let pa = frame_of(old);
                        if old & SHARED != 0 && old & DIRTY != 0 {
                            page::get_page(PhysAddr::new(pa));
                            dirty.push(pa);
                        }
                        if batch.nf == ZAP_BATCH { batch.flush(m, l4); }
                        batch.frames[batch.nf] = pa;
                        batch.nf += 1;
                    }
                } else if is_swap(*e) {
                    crate::mm::swap::free(*e);
                    *e = 0;
                }
                va += 4096;
            }
            if l1.iter().all(|&e| e == 0) {
                l2[i2] = 0;
                batch.push_table(m, l4, l1pa);
                freed_tables = true;
            }
        }
        va = va.max(next2);
        if va & ((1 << 30) - 1) == 0 || va >= end {
            if l2.iter().all(|&e| e & PRESENT == 0) {
                l3[i3] = 0;
                batch.push_table(m, l4, l2pa);
                freed_tables = true;
            }
            free_l3_if_empty(m, l4, i4, l3pa, va, end, &mut batch, &mut freed_tables);
        }
    }
    // Freed page tables may still sit in the paging-structure caches: flush everything.
    if freed_tables { crate::tlb::flush_user_all(l4); }
    else if n > 0 { crate::tlb::flush_user(l4, start, (end - start).div_ceil(4096)); }
    batch.release(m);
    n
}

const ZAP_BATCH: usize = 256;

/// Frames and page tables `zap` took out, to free once the TLB can't reach them.
struct ZapBatch { frames: [u64; ZAP_BATCH], nf: usize, tables: [u64; ZAP_BATCH], nt: usize }

impl ZapBatch {
    fn push_table(&mut self, m: &mut Memory, l4: PhysFrame, pa: u64) {
        if self.nt == ZAP_BATCH { self.flush(m, l4); }
        self.tables[self.nt] = pa;
        self.nt += 1;
    }
    /// Full: flush the TLB (page tables may have gone too), then free what is here.
    fn flush(&mut self, m: &mut Memory, l4: PhysFrame) {
        crate::tlb::flush_user_all(l4);
        self.release(m);
    }
    fn release(&mut self, m: &mut Memory) {
        for &pa in &self.frames[..self.nf] { m.release_frame(PhysFrame::containing_address(PhysAddr::new(pa))); }
        for &t in &self.tables[..self.nt] { crate::frame::free_frame(PhysAddr::new(t)); }
        self.nf = 0;
        self.nt = 0;
    }
}

/// At the end of a slot (or of the zapped range), unhook its PML3 if nothing is left in it.
fn free_l3_if_empty(m: &mut Memory, l4: PhysFrame, i4: usize, l3pa: u64, va: u64, end: u64, batch: &mut ZapBatch, freed: &mut bool) {
    if va & ((1 << 39) - 1) != 0 && va < end { return; }
    if table(l3pa).iter().any(|&e| e & PRESENT != 0) { return; }
    l4_table(l4)[i4] = 0;
    batch.push_table(m, l4, l3pa);
    *freed = true;
}

/// Move the mapped entries of `[from, from+len)` to `[to, to+len)` (mremap). The target
/// range must be empty. Returns false if page tables ran out (some entries moved).
pub fn move_range(m: &mut Memory, l4: PhysFrame, from: u64, to: u64, len: u64) -> bool {
    let mut moves: Vec<(u64, u64)> = Vec::new();
    for_each_entry(m, l4, from, from + len, |va, e| moves.push((va, *e)));
    for (va, e) in moves {
        let Some(dst) = entry(m, l4, to + (va - from), true) else { return false };
        *dst = e;
        if let Some(src) = entry(m, l4, va, false) { *src = 0; }
    }
    let mut none = Vec::new();
    zap(m, l4, from, from + len, &mut none); // nothing left: just frees empty tables
    debug_assert!(none.is_empty());
    crate::tlb::flush_user_all(l4);
    true
}

/// Physical address behind user address `va` of `l4`, if mapped present.
pub fn translate(m: &mut Memory, l4: PhysFrame, va: u64) -> Option<u64> {
    let e = get(m, l4, va & !0xFFF);
    (e & PRESENT != 0).then(|| frame_of(e) + (va & 0xFFF))
}
