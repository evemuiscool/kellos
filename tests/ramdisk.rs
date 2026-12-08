//! The bootloader ramdisk (tools/runner.sh passes target/test-ramdisk.img, an 8 MiB
//! ext2): a writable `BlockDevice` "ram0", and what /disk is mounted from even though
//! an emulated ext2 disk (the AHCI test disk) is also present.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec;
use core::panic::PanicInfo;
use core::sync::atomic::Ordering;
use rust_os::block::{self, BlockDevice, DiskKind, SIMULATE_BARE_METAL};
use rust_os::ext2::{self, MountSource};
use rust_os::{entry_point, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn ram0() -> Arc<BlockDevice> { block::find("ram0").expect("no ram0: the bootloader didn't load the ramdisk") }

#[test_case]
fn bootloader_loads_the_ramdisk() {
    let (virt, len) = rust_os::boot::handover().unwrap().ramdisk.expect("BootInfo has no ramdisk");
    assert_eq!(len, 8 << 20);
    assert_eq!(rust_os::memory::slot_base(rust_os::boot::RAMDISK_SLOT), virt, "mapped at PML4 slot 450");
    // Its frames are not free memory.
    let phys = rust_os::memory::kernel_virt_to_phys(virt).unwrap();
    assert!(!rust_os::frame::memory_map().iter().any(|r| r.kind == bootloader_api::info::MemoryRegionKind::Usable
        && r.start <= phys && phys < r.end), "ramdisk frames are marked usable");
}

#[test_case]
fn ramdisk_is_mounted_at_disk_and_writable() {
    let desc = ext2::init().expect("nothing mounted");
    assert!(desc.contains("on ram0 (RamDisk)"), "{}", desc);
    let d = ram0();
    assert_eq!((d.kind(), d.read_only(), d.sectors()), (DiskKind::Ram, false, (8 << 20) / 512));
    let text = ext2::with(|fs| { let i = fs.lookup(ext2::ROOT_INO, "hello.txt")?; fs.read_all(i) }).unwrap();
    assert_eq!(&text[..], b"hello from the ramdisk\n");
    // Write a file and read it back through the block device.
    let ino = ext2::with(|fs| fs.create(ext2::ROOT_INO, "new.txt", 0o644)).unwrap();
    ext2::with(|fs| fs.write(ino, 0, b"written in RAM")).unwrap();
    let back = ext2::with(|fs| fs.read_all(ino)).unwrap();
    assert_eq!(&back[..], b"written in RAM");
    let mut sb = vec![0u8; 1024];
    d.read(2, &mut sb).unwrap();
    assert_eq!(u16::from_le_bytes([sb[56], sb[57]]), 0xEF53);
}

#[test_case]
fn ramdisk_stays_writable_on_bare_metal() {
    SIMULATE_BARE_METAL.store(true, Ordering::Relaxed);
    let d = ram0();
    assert_eq!(ext2::mount_source(&d), Some(MountSource::RamDisk));
    // A fresh handle on the same driver, made under the bare-metal policy.
    let mut b = vec![0u8; 512];
    d.read(100, &mut b).unwrap();
    d.write(100, &b).unwrap();
    // The emulated AHCI test disk would not be mounted on bare metal.
    let ahci = block::devices().into_iter().find(|x| x.name() == "ahci0p1").unwrap();
    assert_eq!(ext2::mount_source(&ahci), None);
    let (chosen, src) = ext2::choose_device(&block::devices()).unwrap();
    assert_eq!((chosen.name().as_str(), src), ("ram0", MountSource::RamDisk));
    SIMULATE_BARE_METAL.store(false, Ordering::Relaxed);
}
