//! Memory for C: kmalloc (heap, with a size header so kfree needs no size), vmalloc,
//! whole pages from the buddy allocator, address translation, ioremap.
use crate::frame::{self, Zone};
use crate::pat::CacheType;
use alloc::alloc::{alloc, alloc_zeroed, dealloc, Layout};
use core::ffi::c_void;
use x86_64::PhysAddr;

const GFP_DMA32: u32 = 0x4;
const GFP_ZERO: u32 = 0x100;

/// Bytes before every kmalloc block: [size, magic]. Keeps 16-byte alignment.
const HDR: usize = 16;
const MAGIC: usize = 0x6b6d_616c_6c6f_6321; // "kmalloc!"
const FREED: usize = 0x6672_6565_6421_2121;

fn layout(size: usize) -> Option<Layout> { Layout::from_size_align(size.checked_add(HDR)?, 16).ok() }

#[no_mangle]
pub extern "C" fn rk_kmalloc(size: usize, flags: u32) -> *mut c_void {
    let Some(l) = layout(size.max(1)) else { return core::ptr::null_mut() };
    let p = unsafe { if flags & GFP_ZERO != 0 { alloc_zeroed(l) } else { alloc(l) } };
    if p.is_null() { return p as *mut c_void; }
    unsafe {
        (p as *mut usize).write(size.max(1));
        (p as *mut usize).add(1).write(MAGIC);
        p.add(HDR) as *mut c_void
    }
}

unsafe fn header(p: *const c_void) -> (*mut u8, usize) {
    let base = unsafe { (p as *mut u8).sub(HDR) };
    let (size, magic) = unsafe { ((base as *const usize).read(), (base as *const usize).add(1).read()) };
    if magic == FREED { panic!("kfree/ksize of {:p}: already freed (double free)", p); }
    if magic != MAGIC { panic!("kfree/ksize of {:p}: not a kmalloc block (header {:#x})", p, magic); }
    (base, size)
}

#[no_mangle]
pub extern "C" fn rk_kfree(p: *const c_void) {
    if (p as usize) < 4096 || (p as usize) > usize::MAX - 4095 { return; } // NULL, ZERO_SIZE_PTR, ERR_PTR
    unsafe {
        let (base, size) = header(p);
        (base as *mut usize).add(1).write(FREED);
        dealloc(base, layout(size).unwrap());
    }
}

#[no_mangle]
pub extern "C" fn rk_ksize(p: *const c_void) -> usize {
    if p.is_null() { return 0; }
    unsafe { header(p).1 }
}

#[no_mangle]
pub extern "C" fn rk_krealloc(p: *const c_void, size: usize, flags: u32) -> *mut c_void {
    if p.is_null() { return rk_kmalloc(size, flags); }
    if size == 0 { rk_kfree(p); return core::ptr::null_mut(); }
    let old = rk_ksize(p);
    if size <= old { return p as *mut c_void; }
    let n = rk_kmalloc(size, flags);
    if n.is_null() { return n; }
    unsafe {
        core::ptr::copy_nonoverlapping(p as *const u8, n as *mut u8, old);
        if flags & GFP_ZERO != 0 { core::ptr::write_bytes((n as *mut u8).add(old), 0, size - old); }
    }
    rk_kfree(p);
    n
}

#[no_mangle]
pub extern "C" fn rk_vmalloc(size: usize) -> *mut c_void {
    match crate::vmm::vmalloc(size.max(1)) {
        Some(p) => { unsafe { core::ptr::write_bytes(p, 0, size) }; p as *mut c_void }
        None => core::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn rk_vfree(p: *const c_void) {
    if !p.is_null() { crate::vmm::vfree(p as *mut u8); }
}

#[no_mangle]
pub extern "C" fn rk_is_vmalloc(p: *const c_void) -> bool { crate::vmm::is_vmalloc(p as u64) }

#[no_mangle]
pub extern "C" fn __get_free_pages(flags: u32, order: u32) -> u64 {
    if order as usize > frame::MAX_ORDER { return 0; }
    let zone = if flags & GFP_DMA32 != 0 { Zone::Dma32 } else { Zone::Any };
    let Some(p) = frame::alloc_pages(order as usize, zone) else { return 0 };
    let va = crate::memory::phys_offset() + p.as_u64();
    if flags & GFP_ZERO != 0 { unsafe { core::ptr::write_bytes(va as *mut u8, 0, 4096 << order) }; }
    va
}

#[no_mangle]
pub extern "C" fn free_pages(addr: u64, order: u32) {
    if addr == 0 { return; }
    let off = crate::memory::phys_offset();
    assert!(addr >= off && addr % 4096 == 0, "free_pages({:#x}): not a page from __get_free_pages", addr);
    frame::free_pages(PhysAddr::new(addr - off), order as usize);
}

#[no_mangle]
pub extern "C" fn rk_virt_to_phys(p: *const c_void) -> u64 {
    crate::memory::kernel_virt_to_phys(p as u64).unwrap_or(0)
}

/// Does `[phys, phys+len)` overlap RAM (anything in the boot memory map that isn't a
/// device or a hole: free, kernel, firmware)?
#[no_mangle]
pub extern "C" fn rk_is_ram(phys: u64, len: u64) -> bool { crate::frame::overlaps_ram(phys, phys.saturating_add(len.max(1))) }

#[no_mangle]
pub extern "C" fn rk_phys_to_virt(p: u64) -> *mut c_void { (crate::memory::phys_offset() + p) as *mut c_void }

pub(crate) fn cache_type(c: u32) -> Option<CacheType> {
    Some(match c {
        0 => CacheType::WriteBack,
        1 => CacheType::WriteCombining,
        2 => CacheType::Uncached,
        3 => CacheType::UncachedMinus,
        4 => CacheType::WriteThrough,
        _ => return None,
    })
}

#[no_mangle]
pub extern "C" fn rk_ioremap(phys: u64, size: usize, cache: u32) -> *mut c_void {
    let Some(ct) = cache_type(cache) else { return core::ptr::null_mut() };
    match crate::vmm::ioremap(phys, size as u64, ct) {
        Ok(va) => va as *mut c_void,
        Err(e) => { crate::serial_println!("[kc] ioremap({:#x}, {:#x}) failed: {}", phys, size, e); core::ptr::null_mut() }
    }
}

#[no_mangle]
pub extern "C" fn rk_iounmap(p: *const c_void) {
    if !p.is_null() { crate::vmm::iounmap(p as u64); }
}

// ---------------- page mappings and cache attributes ----------------

/// Map `n` RAM pages at the physical addresses in `phys` (page aligned, owned by the
/// caller) at consecutive kernel addresses with cache type `cache` (RK_CACHE_*).
/// Linux's vmap(pages, n, VM_MAP, prot). NULL on failure.
#[no_mangle]
pub unsafe extern "C" fn rk_vmap(phys: *const u64, n: usize, cache: u32) -> *mut c_void {
    let Some(ct) = cache_type(cache) else { return core::ptr::null_mut() };
    if phys.is_null() || n == 0 { return core::ptr::null_mut(); }
    let frames = core::slice::from_raw_parts(phys, n);
    match crate::vmm::vmap(frames, ct) {
        Some(va) => va as *mut c_void,
        None => core::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "C" fn vunmap(p: *const c_void) {
    if !p.is_null() { crate::vmm::vunmap(p as u64 & !0xfff); }
}

/// Linux's set_memory_uc/wc/wb, by physical address: the cache type of the
/// physical-map alias of `pages` RAM pages at `phys`. 0 or -EINVAL.
#[no_mangle]
pub extern "C" fn rk_set_memory_cache(phys: u64, pages: u64, cache: u32) -> i32 {
    let Some(ct) = cache_type(cache) else { return -22 };
    match crate::vmm::set_physmap_cache(phys, pages, ct) {
        Ok(()) => 0,
        Err(e) => { crate::serial_println!("[kc] set_memory_cache({:#x}, {} pages) failed: {}", phys, pages, e); -22 }
    }
}

/// `pages` physically contiguous frames (up to 4 MiB) ending at or below `limit`
/// (a device's DMA mask + 1; 0 = no limit). Returns the physical address or 0. Not
/// zeroed. Free with rk_free_contig.
#[no_mangle]
pub extern "C" fn rk_alloc_contig(pages: u64, limit: u64) -> u64 {
    let r = if limit == 0 || limit > 1 << 46 {
        frame::alloc_contiguous(pages, Zone::Any)
    } else {
        frame::alloc_contiguous_below(pages, limit)
    };
    r.map(|p| p.as_u64()).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn rk_free_contig(phys: u64, pages: u64) {
    if phys != 0 { frame::free_range(PhysAddr::new(phys), pages); }
}
