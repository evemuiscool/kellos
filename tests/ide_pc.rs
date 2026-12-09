//! PIIX IDE: bus-master DMA vs PIO. Runs on the i440fx machine (tests named *_pc are
//! booted with `-machine pc` by tools/runner.sh): q35 has no legacy IDE controller.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use core::panic::PanicInfo;
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};
use rust_os::{frame, serial_println, vmm};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

/// A vmalloc buffer whose pages are physically scattered.
fn scattered_vmalloc(pages: usize) -> *mut u8 {
    let block = frame::alloc_pages(7, frame::Zone::Any).unwrap(); // 128 frames
    for i in (0..128).step_by(2) { frame::free_frame(block + i * 4096u64); }
    let p = vmm::vmalloc(pages * 4096).unwrap();
    for i in (1..128).step_by(2) { frame::free_frame(block + i * 4096u64); }
    p
}

#[test_case]
fn ide_dma_matches_pio() {
    use rust_os::drivers::block::ata::{self, Ata};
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
fn ide_dma_into_odd_buffers_falls_back_to_pio() {
    use rust_os::drivers::block::ata::Ata;
    let d = Ata::primary_slave().unwrap();
    let mut pio = Ata::primary_slave().unwrap();
    pio.disable_dma();
    let mut a = alloc::vec![0u8; 8 * 512 + 1];
    let mut b = alloc::vec![0u8; 8 * 512];
    d.read(0, &mut a[1..]).unwrap(); // odd address: must not be corrupted
    pio.read(0, &mut b).unwrap();
    assert!(a[1..] == b[..]);
}

#[test_case]
fn ext2_mounts_from_ide_on_i440fx() {
    let desc = rust_os::ext2::init().expect("test disk did not mount");
    assert!(desc.contains("on ata0s"), "{}", desc);
}
