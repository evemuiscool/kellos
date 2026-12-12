//! The data partition on the boot stick (block::is_data_partition, ext2::mount_data):
//! QEMU's usb-storage backed by target/test-usbstick.img (tools/mktestdisks.sh), whose
//! partition 4 is "RUSTOS-DATA" (ext2, /hello.txt) and 5 an impostor with the Linux
//! type. It is mounted at /root, written, and the system shut down; the runner then
//! checks the partition with e2fsck and looks for the file. Tests run in name order.
#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(rust_os::test_runner)]
#![reexport_test_harness_main = "test_main"]

extern crate alloc;

use alloc::vec::Vec;
use core::panic::PanicInfo;
use rust_os::drivers::usb;
use rust_os::vfs::mount;
use rust_os::vfs::namei;
use rust_os::vfs::{self, O_CREAT, O_RDONLY, O_TRUNC, O_WRONLY};
use rust_os::{entry_point, ext2, programs, serial_println, BootInfo, BOOTLOADER_CONFIG};

entry_point!(main, config = &BOOTLOADER_CONFIG);

fn main(boot_info: &'static mut BootInfo) -> ! {
    rust_os::init();
    rust_os::init_memory(boot_info);
    vfs::rootfs::init(programs::PROGRAMS);
    serial_println!("[test] usb: {}", usb::init());
    rust_os::process::init();
    test_main();
    rust_os::hlt_loop();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! { rust_os::test_panic_handler(info) }

fn open(path: &str, flags: u32) -> vfs::Result<vfs::FileRef> {
    let r = mount::root_path();
    namei::open(&r, &r, path, flags, 0o644)
}

fn read_all(path: &str) -> Vec<u8> {
    let f = open(path, O_RDONLY).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 { return out; }
        out.extend_from_slice(&buf[..n]);
    }
}

#[test_case]
fn a_only_the_real_data_partition_qualifies() {
    let devs = rust_os::block::devices();
    let ok: Vec<_> = devs.iter().filter(|d| ext2::is_data_device(d)).map(|d| d.name()).collect();
    assert_eq!(ok, ["usb0-part4"], "partition 5 has the wrong type; nothing else is named RUSTOS-DATA");
}

#[test_case]
fn b_it_mounts_at_root_and_keeps_its_files() {
    let desc = ext2::mount_data("/root").expect("no data partition").expect("mount failed");
    serial_println!("[test] /root: {}", desc);
    assert!(desc.contains("usb0-part4") && desc.contains("rustos-data"), "{}", desc);
    assert_eq!(read_all("/root/hello.txt"), b"hello from the data partition\n");
}

#[test_case]
fn c_writes_land_on_it() {
    let r = mount::root_path();
    namei::mkdir(&r, &r, "/root/notes", 0o755).unwrap();
    let f = open("/root/notes/persist.txt", O_CREAT | O_WRONLY | O_TRUNC).unwrap();
    let line = b"written on rust-os\n";
    for _ in 0..2000 { f.write(line).unwrap(); } // 38 KB: several 4 KiB blocks
    drop(f);
    assert_eq!(read_all("/root/notes/persist.txt").len(), 2000 * line.len());
}

#[test_case]
fn z_shut_down_cleanly() {
    mount::sync_all().expect("sync");
    mount::shutdown();
    assert!(!mount::mounts().iter().any(|m| m.sb.fs_type == "ext2"), "ext2 still mounted after shutdown");
    serial_println!("[test] unmounted; the runner checks the data partition with e2fsck");
}
