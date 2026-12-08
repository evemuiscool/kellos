//! DMA API: coherent buffers, streaming maps, scatter-gather lists (kernel and user
//! buffers), and the IDE bus-master DMA driver that uses them.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use bootloader::{entry_point, BootInfo};
use core::panic::PanicInfo;
use rust_os::dma::{self, Direction, DmaDevice, DmaError};
use rust_os::{frame, memory, serial_println, vmm};

entry_point!(main);

fn main(boot_info: &'static BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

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
    use rust_os::process::{self, USER_START};
    use x86_64::structures::paging::PageTableFlags as F;
    rust_os::fs::init(rust_os::programs::PROGRAMS);
    let image = rust_os::programs::find("hello").expect("hello");
    let (l4, entry) = memory::with(|m| {
        let l = process::load_image(m, image, &[String::from("hello")], &[]).unwrap();
        process::map_user_range(m, l.l4, 0x20_0000_0000, 0x20_0000_0000 + 64 * 1024,
            F::PRESENT | F::WRITABLE | F::USER_ACCESSIBLE | F::NO_EXECUTE).unwrap();
        (l.l4, l.entry)
    });
    let sg = dma::dma_map_user_sg(&DEV, l4, 0x20_0000_0000 + 10, 60 * 1024, Direction::FromDevice).unwrap();
    assert_eq!(sg.total, 60 * 1024);
    for e in &sg.entries { assert!(e.len as u64 <= 64 * 1024); }
    // The program's code is read-only: a device may read it but not write it.
    assert!(entry >= USER_START);
    assert!(dma::dma_map_user_sg(&DEV, l4, entry, 16, Direction::ToDevice).is_ok());
    assert_eq!(dma::dma_map_user_sg(&DEV, l4, entry, 16, Direction::FromDevice).unwrap_err(), DmaError::ReadOnly);
    assert_eq!(dma::dma_map_user_sg(&DEV, l4, 0x30_0000_0000, 16, Direction::ToDevice).unwrap_err(), DmaError::NotMapped);
    memory::with(|m| process::destroy_address_space(m, l4));
}

// ---- IDE bus-master DMA (PIIX) ----

#[test_case]
fn ide_dma_matches_pio() {
    use rust_os::ata::{self, Ata};
    let dma_disk = Ata::primary_slave().expect("no IDE disk");
    assert!(dma_disk.dma_enabled(), "PIIX bus-master DMA not found");
    let mut pio_disk = Ata::primary_slave().unwrap();
    pio_disk.disable_dma();
    let n = 300 * 512; // > 256 sectors: several commands, several PRD entries
    // Read the first sectors both ways into a scattered vmalloc buffer / a Vec.
    let buf = scattered_vmalloc(n / 4096 + 1);
    let dbuf = unsafe { core::slice::from_raw_parts_mut(buf, n) };
    let d0 = ata::DMA_SECTORS.load(core::sync::atomic::Ordering::Relaxed);
    dma_disk.read(0, dbuf).unwrap();
    assert!(ata::DMA_SECTORS.load(core::sync::atomic::Ordering::Relaxed) >= d0 + 300, "read did not use DMA");
    let mut pbuf = alloc::vec![0u8; n];
    pio_disk.read(0, &mut pbuf).unwrap();
    assert!(dbuf == &pbuf[..], "DMA and PIO reads differ");
    assert!(pbuf.iter().any(|&b| b != 0), "disk starts with zeros only?");
    // Write a pattern by DMA near the end of the disk (the test disk is a snapshot),
    // read it back by PIO.
    let lba = dma_disk.sectors - 300;
    for (i, b) in dbuf.iter_mut().enumerate() { *b = (i * 7 % 253) as u8; }
    dma_disk.write(lba, dbuf).unwrap();
    pio_disk.read(lba, &mut pbuf).unwrap();
    assert!(dbuf == &pbuf[..], "DMA write didn't land");
    // And the other way round.
    for (i, b) in pbuf.iter_mut().enumerate() { *b = (i * 13 % 251) as u8; }
    pio_disk.write(lba, &pbuf).unwrap();
    dbuf.fill(0);
    dma_disk.read(lba, dbuf).unwrap();
    assert!(dbuf == &pbuf[..], "DMA read after PIO write differs");
    vmm::vfree(buf);
    // Rough speed comparison (TCG: not representative of hardware).
    let mut big = alloc::vec![0u8; 4 << 20];
    let t = |d: &Ata, b: &mut [u8]| {
        let t0 = unsafe { core::arch::x86_64::_rdtsc() };
        d.read(0, b).unwrap();
        (unsafe { core::arch::x86_64::_rdtsc() } - t0) / rust_os::time::tsc_mhz().max(1)
    };
    let (td, tp) = (t(&dma_disk, &mut big), t(&pio_disk, &mut big));
    serial_println!("[dma] 4 MiB disk read: DMA {} us, PIO {} us", td, tp);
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

#[test_case]
fn ide_dma_into_odd_buffers_falls_back_to_pio() {
    use rust_os::ata::Ata;
    let d = Ata::primary_slave().unwrap();
    let mut pio = Ata::primary_slave().unwrap();
    pio.disable_dma();
    let mut a = alloc::vec![0u8; 8 * 512 + 1];
    let mut b = alloc::vec![0u8; 8 * 512];
    d.read(0, &mut a[1..]).unwrap(); // odd address: must not be corrupted
    pio.read(0, &mut b).unwrap();
    assert!(a[1..] == b[..]);
}
