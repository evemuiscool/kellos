//! DMA API: coherent buffers, streaming maps, scatter-gather lists (kernel and user
//! buffers). (The drivers using it have their own tests: ide_pc.rs, ahci.rs.)
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(kellos::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use kellos::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use core::panic::PanicInfo;
use kellos::dma::{self, Direction, DmaDevice, DmaError};
use kellos::{frame, memory, vmm};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    kellos::init();
    kellos::init_memory(boot_info);
    test_main();
    kellos::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { kellos::test_panic_handler(info) }

const DEV: DmaDevice = DmaDevice::new("test", None);

#[test_case]
fn coherent_buffers() {
    let free0 = frame::free_frames();
    let (v, b) = dma::dma_alloc_coherent(&DEV, 3 * 4096 + 5, false).unwrap();
    assert_eq!(free0 - frame::free_frames(), 4, "exactly 4 frames");
    let s = unsafe { core::slice::from_raw_parts_mut(v as *mut u8, 4 * 4096) };
    assert!(s.iter().all(|&x| x == 0), "zeroed");
    s.fill(0xAB);
    for page in 0..4 { assert_eq!(memory::kernel_virt_to_phys(v + page * 4096), Some(b + page * 4096), "contiguous"); }
    dma::dma_free_coherent(&DEV, v, b, 3 * 4096 + 5);
    assert_eq!(frame::free_frames(), free0);
    // 4 MiB, below 4 GiB, and a 32-bit device gets DMA32 memory automatically.
    let dev32 = DmaDevice::new("dev32", None).with_mask_bits(32);
    let (v, b) = dma::dma_alloc_coherent(&dev32, 4 << 20, false).unwrap();
    assert!(b + (4 << 20) <= 1 << 32);
    dma::dma_free_coherent(&dev32, v, b, 4 << 20);
    assert_eq!(dma::coherent_bytes(), 0);
}

#[test_case]
fn streaming_single_and_mask() {
    let (v, b) = dma::dma_alloc_coherent(&DEV, 8192, false).unwrap();
    assert_eq!(dma::dma_map_single(&DEV, v + 100, 5000, Direction::ToDevice), Ok(b + 100));
    // A 20-bit device can't reach it (no bounce buffers yet).
    let tiny = DmaDevice::new("isa", None).with_mask_bits(20);
    if b + 8192 > 1 << 20 { assert_eq!(dma::dma_map_single(&tiny, v, 8192, Direction::ToDevice), Err(DmaError::BeyondMask)); }
    dma::dma_free_coherent(&DEV, v, b, 8192);
    // Heap buffers work too (the heap uses 2 MiB pages, so small ones are contiguous).
    let heap: Vec<u8> = alloc::vec![1; 3000];
    let bus = dma::dma_map_single(&DEV, heap.as_ptr() as u64, heap.len(), Direction::ToDevice).unwrap();
    assert_eq!(unsafe { *((memory::phys_offset() + bus) as *const u8) }, 1);
}

/// A vmalloc buffer whose pages are deliberately scattered: free every other frame of
/// a block first, so vmalloc picks up the holes.
fn scattered_vmalloc(pages: usize) -> *mut u8 {
    let block = frame::alloc_pages(7, frame::Zone::Any).unwrap(); // 128 frames
    for i in (0..128).step_by(2) { frame::free_frame(block + i * 4096u64); }
    let p = vmm::vmalloc(pages * 4096).unwrap();
    for i in (1..128).step_by(2) { frame::free_frame(block + i * 4096u64); }
    p
}

#[test_case]
fn scatter_gather_of_vmalloc_buffer() {
    let p = scattered_vmalloc(16);
    let (va, len) = (p as u64 + 100, 16 * 4096 - 300);
    assert_eq!(dma::dma_map_single(&DEV, va, len, Direction::FromDevice), Err(DmaError::NotContiguous));
    let sg = dma::dma_map_sg(&DEV, va, len, Direction::FromDevice).unwrap();
    assert_eq!(sg.total, len as u64);
    assert!(sg.entries.len() > 1, "{:?}", sg.entries);
    // Walk the buffer: the segments must describe exactly its bytes, in order.
    let mut off = 0u64;
    for e in &sg.entries {
        for k in (0..e.len as u64).step_by(512) {
            assert_eq!(memory::kernel_virt_to_phys(va + off + k), Some(e.bus + k));
        }
        off += e.len as u64;
    }
    // Physically adjacent pages were merged: never two touching segments.
    for w in sg.entries.windows(2) { assert_ne!(w[0].bus + w[0].len as u64, w[1].bus); }
    vmm::vfree(p);
}

#[test_case]
fn scatter_gather_limits() {
    // One contiguous 256 KiB buffer, mapped at an odd offset through a device with
    // 8 KiB segments and a 64 KiB boundary (like an IDE PRD with a smaller limit).
    let (v, b) = dma::dma_alloc_coherent(&DEV, 256 << 10, false).unwrap();
    let dev = DmaDevice::new("limits", None).with_max_segment(8192).with_boundary(64 << 10);
    let (va, len) = (v + 1000, (200 << 10) + 7);
    let sg = dma::dma_map_sg(&dev, va, len, Direction::ToDevice).unwrap();
    assert_eq!(sg.total, len as u64);
    let mut expect = b + 1000;
    for e in &sg.entries {
        assert!(e.len as u64 <= 8192);
        assert_eq!(e.bus >> 16, (e.bus + e.len as u64 - 1) >> 16, "segment crosses 64 KiB: {:?}", e);
        assert_eq!(e.bus, expect, "segments are in order and gap-free");
        expect += e.len as u64;
    }
    // Without limits it's a single segment.
    let big = DmaDevice::new("big", None).with_max_segment(1 << 30);
    assert_eq!(dma::dma_map_sg(&big, va, len, Direction::ToDevice).unwrap().entries.len(), 1);
    dma::dma_free_coherent(&DEV, v, b, 256 << 10);
}

#[test_case]
fn scatter_gather_of_user_buffer() {
    use kellos::mm::{self, fault, VM_READ, VM_WRITE};
    use kellos::process::USER_START;
    use kellos::vfs;
    vfs::rootfs::init(kellos::programs::PROGRAMS);
    let root = vfs::mount::root_path();
    let f = vfs::namei::open(&root, &root, "/usr/bin/hello", vfs::O_RDONLY, 0).expect("open hello");
    let l = mm::exec::load(&f, "/bin/hello", &[String::from("hello")], &[], &Default::default()).unwrap();
    let (mm, l4, entry) = (l.mm.clone(), l.mm.l4, l.entry);
    mm::map_anon(&mm, 0x20_0000_0000, 64 * 1024, VM_READ | VM_WRITE).unwrap();
    fault::populate(&mm, 0x20_0000_0000, 0x20_0000_0000 + 64 * 1024, true);
    fault::populate(&mm, entry, entry + 16, false);
    let sg = dma::dma_map_user_sg(&DEV, l4, 0x20_0000_0000 + 10, 60 * 1024, Direction::FromDevice).unwrap();
    assert_eq!(sg.total, 60 * 1024);
    for e in &sg.entries { assert!(e.len as u64 <= 64 * 1024); }
    // The program's code is read-only: a device may read it but not write it.
    assert!(entry >= USER_START);
    assert!(dma::dma_map_user_sg(&DEV, l4, entry, 16, Direction::ToDevice).is_ok());
    assert_eq!(dma::dma_map_user_sg(&DEV, l4, entry, 16, Direction::FromDevice).unwrap_err(), DmaError::ReadOnly);
    assert_eq!(dma::dma_map_user_sg(&DEV, l4, 0x30_0000_0000, 16, Direction::ToDevice).unwrap_err(), DmaError::NotMapped);
    drop(l);
    drop(mm);
    assert_eq!(mm::mm_count(), 0, "address space freed");
}

#[test_case]
fn coherent_buffer_mapped_into_user_space() {
    use kellos::mm::{self, pt, Vma, VM_READ, VM_WRITE, VM_SHARED, VM_MAYALL};
    let (v, b) = dma::dma_alloc_coherent(&DEV, 3 * 4096, false).unwrap();
    unsafe { core::ptr::write_volatile((v + 4096 + 8) as *mut u64, 0x5eed) };
    let mm = mm::Mm::new(&mm::LAYOUT_64).unwrap();
    let at = 0x20_0000_0000;
    let mut vma = Vma::new(at, at + 2 * 4096, VM_READ | VM_WRITE | VM_SHARED | VM_MAYALL);
    assert!(dma::dma_mmap_coherent(&mut vma, v, 3 * 4096, 2 * 4096).is_err(), "past the buffer");
    dma::dma_mmap_coherent(&mut vma, v, 3 * 4096, 4096).unwrap();
    mm::populate_pfn(&mm, &vma).unwrap();
    mm.vm.lock().insert(vma);
    let pa = memory::with(|m| pt::translate(m, mm.l4, at + 8)).expect("mapped");
    assert_eq!(pa, b + 4096 + 8, "the second page of the buffer");
    let free = frame::free_frames();
    drop(mm);
    // Only the page tables (at most 4 levels) come back, not the 2 mapped buffer pages.
    assert!(frame::free_frames() - free <= 4, "the buffer's frames must not be freed with the mapping");
    assert_eq!(unsafe { core::ptr::read_volatile((v + 4096 + 8) as *const u64) }, 0x5eed);
    dma::dma_free_coherent(&DEV, v, b, 3 * 4096);
}

#[test_case]
fn misaligned_segments_are_refused() {
    let dev = DmaDevice::new("ide-like", None).with_alignment(4);
    let (v, b) = dma::dma_alloc_coherent(&dev, 8192, false).unwrap();
    assert!(dma::dma_map_sg(&dev, v, 4096, Direction::FromDevice).is_ok());
    assert_eq!(dma::dma_map_sg(&dev, v + 1, 4096, Direction::FromDevice).unwrap_err(), DmaError::Misaligned);
    assert_eq!(dma::dma_map_sg(&dev, v, 4095, Direction::FromDevice).unwrap_err(), DmaError::Misaligned);
    assert_eq!(dma::dma_map_single(&dev, v + 2, 16, Direction::ToDevice), Err(DmaError::Misaligned));
    dma::dma_free_coherent(&dev, v, b, 8192);
}

