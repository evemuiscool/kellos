//! Physical frame allocator (buddy), and later the kernel VA allocator / heap / PAT.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec::Vec;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use rust_os::frame::{self, Zone, MAX_ORDER, PAGE};
use rust_os::memory;
use x86_64::PhysAddr;

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn virt(p: PhysAddr) -> *mut u8 { (memory::phys_offset() + p.as_u64()) as *mut u8 }

#[test_case]
fn totals_match_the_boot_memory_map() {
    let s = frame::stats();
    // QEMU -m 1G: just under 1 GiB usable once BIOS areas and the kernel are excluded.
    assert!(s.total_frames * PAGE > 900 << 20 && s.total_frames * PAGE <= 1 << 30, "{:?}", s);
    assert!(s.free_frames < s.total_frames && s.free_frames > s.total_frames / 2, "{:?}", s);
    // Everything is below 4 GiB with 1 GiB of RAM.
    assert_eq!(s.dma32_total, s.total_frames);
    let blocks: u64 = (0..=MAX_ORDER).map(|o| s.free_blocks[o] << o).sum();
    assert_eq!(blocks, s.free_frames, "free-list contents disagree with the counters");
}

#[test_case]
fn single_frames_alloc_and_free() {
    let before = frame::free_frames();
    let mut v = Vec::new();
    for _ in 0..1000 {
        let f = frame::alloc_frame().expect("out of frames");
        assert_eq!(f.as_u64() % PAGE, 0);
        assert_ne!(f.as_u64(), 0);
        unsafe { virt(f).write_bytes(0x5A, PAGE as usize) }; // must be real, mapped RAM
        v.push(f);
    }
    let mut sorted: Vec<u64> = v.iter().map(|f| f.as_u64()).collect();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 1000, "a frame was handed out twice");
    assert_eq!(frame::free_frames(), before - 1000);
    for f in v { frame::free_frame(f); }
    assert_eq!(frame::free_frames(), before);
}

#[test_case]
fn contiguous_blocks_are_aligned_and_coalesce() {
    let before = frame::stats();
    for order in 0..=MAX_ORDER {
        let a = frame::alloc_pages(order, Zone::Any).expect("no block of this order");
        assert_eq!(a.as_u64() % (PAGE << order), 0, "order {} block misaligned", order);
        unsafe { virt(a).write_bytes(0xA5, (PAGE << order) as usize) };
        frame::free_pages(a, order);
    }
    // Everything merged back: same free total, and the same number of 4 MiB blocks.
    let after = frame::stats();
    assert_eq!(after.free_frames, before.free_frames);
    assert_eq!(after.free_blocks[MAX_ORDER], before.free_blocks[MAX_ORDER]);
}

#[test_case]
fn many_4mib_blocks() {
    // 64 x 4 MiB = 256 MiB of contiguous chunks, then all back.
    let before = frame::free_frames();
    let v: Vec<PhysAddr> = (0..64).map(|_| frame::alloc_pages(MAX_ORDER, Zone::Any).expect("4 MiB block")).collect();
    for w in v.windows(2) { assert!(w[0].as_u64().abs_diff(w[1].as_u64()) >= 4 << 20); }
    for a in v { frame::free_pages(a, MAX_ORDER); }
    assert_eq!(frame::free_frames(), before);
    assert!(frame::alloc_pages(MAX_ORDER + 1, Zone::Any).is_none(), "orders above MAX_ORDER are refused");
}

#[test_case]
fn dma32_zone() {
    for order in [0, 4, MAX_ORDER] {
        let a = frame::alloc_pages(order, Zone::Dma32).expect("DMA32 block");
        assert!(a.as_u64() + (PAGE << order) <= 1 << 32);
        frame::free_pages(a, order);
    }
}

#[test_case]
fn exact_contiguous_allocations() {
    let before = frame::free_frames();
    // 3 frames: an order-2 block whose 4th frame is returned immediately.
    let a = frame::alloc_contiguous(3, Zone::Dma32).unwrap();
    assert_eq!(frame::free_frames(), before - 3);
    let b = frame::alloc_contiguous(1000, Zone::Any).unwrap();
    assert_eq!(frame::free_frames(), before - 1003);
    frame::free_range(a, 3);
    frame::free_range(b, 1000);
    assert_eq!(frame::free_frames(), before);
}

#[test_case]
fn per_frame_metadata_tracks_references() {
    use rust_os::page::{self, PG_ANON, PG_COW};
    use x86_64::structures::paging::PhysFrame;
    let before = frame::free_frames();
    // The buddy allocator hands frames out with one reference and resets the metadata.
    let a = frame::alloc_frame().unwrap();
    let p = page::page(a);
    assert_eq!(p.count(), 1);
    assert_eq!(p.flags(), 0);
    assert_eq!(p.phys(), a);
    // Copy-on-write sharing (what fork does) goes through the same refcount.
    let f = PhysFrame::containing_address(a);
    p.set(PG_ANON);
    memory::with(|m| m.share_frame(f));
    assert_eq!(p.count(), 2);
    assert!(p.test(PG_COW) && memory::with(|m| m.is_shared(f)));
    memory::with(|m| m.release_frame(f));
    assert_eq!(p.count(), 1);
    assert!(!p.test(PG_COW), "the last user is no longer copy-on-write");
    // Pins hold a reference.
    page::pin_page(a);
    assert_eq!((p.count(), p.pincount.load(core::sync::atomic::Ordering::Relaxed)), (2, 1));
    page::unpin_page(a);
    // Dirty sectors.
    p.mark_dirty_sectors(page::sectors_for(1000, 1600));
    assert_eq!(p.dirty_sectors(), 0b1110); // sectors 1, 2 and 3
    assert_eq!(p.take_dirty(), 0b1110);
    assert_eq!(p.dirty_sectors(), 0);
    // The last reference frees the frame and clears the metadata.
    memory::with(|m| m.release_frame(f));
    assert_eq!(p.count(), 0);
    assert_eq!(frame::free_frames(), before);
}

#[test_case]
fn meminfo_reports_the_allocator() {
    let text = alloc::string::String::from_utf8(rust_os::vfs::procfs::meminfo()).unwrap();
    let field = |name: &str| -> u64 {
        let line = text.lines().find(|l| l.starts_with(name)).unwrap_or_else(|| panic!("no {} in {}", name, text));
        line.split_whitespace().nth(1).unwrap().parse().unwrap()
    };
    let s = frame::stats();
    assert_eq!(field("MemTotal:"), s.total_frames * 4);
    let free = field("MemFree:");
    assert!(free.abs_diff(s.free_frames * 4) < 256, "MemFree {} vs {}", free, s.free_frames * 4);
}

// ---------------- vmalloc ----------------

use rust_os::vmm;

#[test_case]
fn vmalloc_maps_scattered_frames_contiguously() {
    let size = 1 << 20;
    let p = vmm::vmalloc(size).expect("vmalloc");
    assert!(vmm::is_vmalloc(p as u64));
    let s = unsafe { core::slice::from_raw_parts_mut(p, size) };
    assert!(s.iter().all(|&b| b == 0), "vmalloc memory is zeroed");
    for (i, b) in s.iter_mut().enumerate() { *b = (i % 251) as u8; }
    // Each page is a separate frame; the bytes are really there (read via the phys map).
    for page in 0..size / 4096 {
        let va = p as u64 + page as u64 * 4096 + 123;
        let pa = memory::kernel_virt_to_phys(va).expect("vmalloc page not mapped");
        let via_physmap = unsafe { *((memory::phys_offset() + pa) as *const u8) };
        assert_eq!(via_physmap, ((page * 4096 + 123) % 251) as u8);
    }
    vmm::vfree(p);
    assert!(memory::kernel_virt_to_phys(p as u64).is_none(), "vfree left the page mapped");
}

#[test_case]
fn vmalloc_guard_pages_and_reuse() {
    let a = vmm::vmalloc(3 * 4096).unwrap() as u64;
    let b = vmm::vmalloc(4096).unwrap() as u64;
    assert!(b >= a + 4 * 4096, "no guard page between allocations: {:#x} {:#x}", a, b);
    assert!(memory::kernel_virt_to_phys(a + 3 * 4096).is_none(), "guard page is mapped");
    assert!(memory::kernel_virt_to_phys(a + 2 * 4096).is_some());
    vmm::vfree(a as *mut u8);
    vmm::vfree(b as *mut u8);
    // Freed VA is reused (first fit) and frames come back.
    let before = frame::free_frames();
    let c = vmm::vmalloc(3 * 4096).unwrap() as u64;
    assert_eq!(c, a);
    vmm::vfree(c as *mut u8);
    assert_eq!(frame::free_frames(), before);
}

#[test_case]
fn vmalloc_is_visible_in_address_spaces_created_earlier() {
    // A process PML4 is a copy of the kernel's taken when the process is created.
    // Take such a copy *before* allocating: the new mapping must still be visible in
    // it, because the vmalloc slot's PML3 is shared.
    let copy = frame::alloc_frame().unwrap();
    unsafe {
        let k = (memory::phys_offset() + x86_64::registers::control::Cr3::read().0.start_address().as_u64()) as *const u64;
        core::ptr::copy_nonoverlapping(k, virt(copy) as *mut u64, 512);
    }
    let p = vmm::vmalloc(8192).unwrap() as u64;
    let l4 = x86_64::structures::paging::PhysFrame::containing_address(copy);
    assert_eq!(memory::walk(l4, p).map(|x| x.0), memory::kernel_virt_to_phys(p));
    assert!(memory::walk(l4, p).is_some());
    vmm::vfree(p as *mut u8);
    frame::free_frame(copy);
}

#[test_case]
fn vmalloc_large_and_frees_everything() {
    let warm = vmm::vmalloc(64 << 20).unwrap(); // page tables for this range stay after vfree
    vmm::vfree(warm);
    let before = frame::free_frames();
    let p = vmm::vmalloc(64 << 20).expect("64 MiB vmalloc");
    assert_eq!(frame::free_frames(), before - (64 << 20) / 4096);
    unsafe { p.add((64 << 20) - 1).write(7) };
    vmm::vfree(p);
    assert_eq!(frame::free_frames(), before);
    assert_eq!(vmm::vmalloc_stats().allocations, 0);
}

// ---------------- PAT ----------------

use rust_os::pat::{self, CacheType};

#[test_case]
fn pat_programmed_with_linux_layout() {
    assert!(pat::cpu_has_pat(), "QEMU's CPU models all have PAT");
    assert!(pat::pat_enabled());
    assert_eq!(pat::read_pat(), 0x0407_0506_0007_0106, "IA32_PAT");
}

#[test_case]
fn cache_type_pte_bits() {
    use rust_os::memory::pte::*;
    assert_eq!(CacheType::WriteBack.pte_bits(false), 0);
    assert_eq!(CacheType::WriteCombining.pte_bits(false), PWT);
    assert_eq!(CacheType::UncachedMinus.pte_bits(false), PCD);
    assert_eq!(CacheType::Uncached.pte_bits(false), PCD | PWT);
    assert_eq!(CacheType::WriteThrough.pte_bits(false), PAT_4K | PCD | PWT);
    // 2 MiB / 1 GiB entries: the PAT bit moves to bit 12 (bit 7 is PS there).
    assert_eq!(CacheType::WriteThrough.pte_bits(true), PAT_HUGE | PCD | PWT);
    assert_eq!(PAT_4K, 1 << 7);
    assert_eq!(PAT_HUGE, 1 << 12);
    for t in [CacheType::WriteBack, CacheType::WriteCombining, CacheType::UncachedMinus, CacheType::Uncached, CacheType::WriteThrough] {
        for huge in [false, true] {
            assert_eq!(CacheType::from_pte(t.pte_bits(huge), huge), Some(t), "{:?} huge={}", t, huge);
        }
    }
}

#[test_case]
fn mtrrs_are_readable() {
    let (_def, enabled, vars) = pat::read_mtrrs().expect("MTRRs");
    assert!(enabled);
    for r in vars { assert!(r.size.is_power_of_two() && r.base % r.size == 0, "{:?}", r); }
}
